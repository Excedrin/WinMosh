//! Windows-native terminal renderer using crossterm.
//!
//! Reads the terminal framebuffer and emits minimal crossterm commands
//! to update the physical display. Uses differential rendering to only
//! update cells that have changed.

use crate::terminal::{Attributes, Cell, Color, Framebuffer, Hyperlink};
use crossterm::{
    cursor,
    event::{DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste},
    execute, queue,
    style::{self, Attribute, SetAttribute, SetBackgroundColor, SetForegroundColor},
    terminal::{self, ClearType},
};
use std::io::{self, Write};
use std::sync::Arc;

/// Convert our Color type to crossterm's Color type.
fn to_crossterm_color(color: Color) -> style::Color {
    match color {
        Color::Default => style::Color::Reset,
        Color::Indexed(idx) => match idx {
            0 => style::Color::Black,
            1 => style::Color::DarkRed,
            2 => style::Color::DarkGreen,
            3 => style::Color::DarkYellow,
            4 => style::Color::DarkBlue,
            5 => style::Color::DarkMagenta,
            6 => style::Color::DarkCyan,
            7 => style::Color::Grey,
            8 => style::Color::DarkGrey,
            9 => style::Color::Red,
            10 => style::Color::Green,
            11 => style::Color::Yellow,
            12 => style::Color::Blue,
            13 => style::Color::Magenta,
            14 => style::Color::Cyan,
            15 => style::Color::White,
            n => style::Color::AnsiValue(n),
        },
        Color::Rgb(r, g, b) => style::Color::Rgb { r, g, b },
    }
}

/// The terminal renderer.
pub struct Renderer {
    /// Previous frame state for differential rendering.
    prev_cells: Vec<Vec<Cell>>,
    prev_cursor: (usize, usize),
    prev_cursor_visible: bool,
    prev_clipboard_sequence: u64,
    prev_title_initialized: bool,
    prev_icon_title: String,
    prev_title: String,
    /// Dimensions.
    width: usize,
    height: usize,
    /// Whether we need a full redraw.
    force_redraw: bool,
}

impl Renderer {
    /// Create a new renderer for the given terminal dimensions.
    pub fn new(width: usize, height: usize) -> Self {
        Self {
            prev_cells: vec![vec![Cell::default(); width]; height],
            prev_cursor: (0, 0),
            prev_cursor_visible: true,
            prev_clipboard_sequence: 0,
            prev_title_initialized: false,
            prev_icon_title: String::new(),
            prev_title: String::new(),
            width,
            height,
            force_redraw: true,
        }
    }

    /// Resize the renderer (forces a full redraw).
    pub fn resize(&mut self, width: usize, height: usize) {
        self.width = width;
        self.height = height;
        self.prev_cells = vec![vec![Cell::default(); width]; height];
        self.force_redraw = true;
    }

    /// Force a full redraw on the next render call.
    pub fn force_redraw(&mut self) {
        self.force_redraw = true;
    }

    /// Render the framebuffer to the terminal, only updating changed cells.
    pub fn render(&mut self, fb: &Framebuffer) -> io::Result<()> {
        let mut stdout = io::stdout();
        let mut current_hyperlink = None;

        // Hide cursor during rendering to avoid flicker
        queue!(stdout, cursor::Hide)?;
        // Printing the bottom-right cell must not scroll the physical screen.
        // Cursor moves below make wrapping unnecessary while painting a frame.
        write!(stdout, "\x1b[?7l")?;

        let full_redraw = self.force_redraw || fb.width != self.width || fb.height != self.height;

        if full_redraw {
            // Full redraw
            queue!(
                stdout,
                terminal::Clear(ClearType::All),
                cursor::MoveTo(0, 0)
            )?;

            self.width = fb.width;
            self.height = fb.height;

            let mut last_fg = Color::Default;
            let mut last_bg = Color::Default;
            let mut last_attrs = Attributes::default();

            for row in 0..fb.height {
                queue!(stdout, cursor::MoveTo(0, row as u16))?;
                for col in 0..fb.width {
                    let cell = &fb.cells[row][col];
                    // Continuation columns are displayed as part of the
                    // preceding wide cell; emitting them would double-print.
                    if cell.width == 0 {
                        continue;
                    }
                    emit_hyperlink(&mut stdout, &mut current_hyperlink, cell.hyperlink.as_ref())?;
                    self.emit_cell(
                        &mut stdout,
                        cell,
                        &mut last_fg,
                        &mut last_bg,
                        &mut last_attrs,
                    )?;
                }
            }

            // Reset attributes
            queue!(stdout, style::ResetColor, SetAttribute(Attribute::Reset))?;

            // Update prev state
            self.prev_cells = fb.cells.clone();
            self.force_redraw = false;
        } else {
            // Differential rendering: only update dirty cells.
            // Wide cells are compared and redrawn as (head, continuation)
            // pairs, and we always issue an absolute MoveTo before writing:
            // a wide glyph advances the physical cursor by 2 columns, so
            // relative cursor tracking would silently drift off-grid.
            let mut last_fg = Color::Default;
            let mut last_bg = Color::Default;
            let mut last_attrs = Attributes::default();
            let mut any_update = false;

            for row in 0..fb.height.min(self.prev_cells.len()) {
                for col in 0..fb.width.min(self.prev_cells[row].len()) {
                    let cell = &fb.cells[row][col];
                    if cell.width == 0 {
                        continue; // part of the preceding wide cell
                    }
                    let prev = &self.prev_cells[row][col];

                    // Compare the full wide pair (head + continuation).
                    let (cont, prev_cont) = if cell.width == 2 && col + 1 < fb.width {
                        (
                            Some(fb.cells[row][col + 1].clone()),
                            Some(self.prev_cells[row][col + 1].clone()),
                        )
                    } else {
                        (None, None)
                    };

                    let changed = cell != prev || cont != prev_cont;
                    if changed {
                        queue!(stdout, cursor::MoveTo(col as u16, row as u16))?;
                        emit_hyperlink(
                            &mut stdout,
                            &mut current_hyperlink,
                            cell.hyperlink.as_ref(),
                        )?;

                        self.emit_cell(
                            &mut stdout,
                            cell,
                            &mut last_fg,
                            &mut last_bg,
                            &mut last_attrs,
                        )?;

                        any_update = true;

                        // Sync both halves of our shadow state.
                        self.prev_cells[row][col] = cell.clone();
                        if let Some(c) = cont {
                            self.prev_cells[row][col + 1] = c;
                        }
                    }
                }
            }

            // Reset attributes after differential update
            if any_update {
                queue!(stdout, style::ResetColor, SetAttribute(Attribute::Reset))?;
            }
        }

        // Restore cursor position and visibility
        let cursor_row = fb.cursor_row.min(fb.height.saturating_sub(1));
        let cursor_col = fb.cursor_col.min(fb.width.saturating_sub(1));

        queue!(stdout, cursor::MoveTo(cursor_col as u16, cursor_row as u16))?;

        if fb.cursor_visible {
            queue!(stdout, cursor::Show)?;
        }

        // Close any link before the next frame or unrelated terminal output.
        emit_hyperlink(&mut stdout, &mut current_hyperlink, None)?;
        write!(stdout, "\x1b[?7h")?;

        if fb.title_initialized
            && (!self.prev_title_initialized
                || fb.icon_title != self.prev_icon_title
                || fb.title != self.prev_title)
        {
            let initial = !self.prev_title_initialized;
            let icon_changed = initial || fb.icon_title != self.prev_icon_title;
            let title_changed = initial || fb.title != self.prev_title;
            if fb.icon_title == fb.title && (icon_changed || title_changed) {
                write!(stdout, "\x1b]0;{}\x07", fb.title)?;
            } else {
                if icon_changed {
                    write!(stdout, "\x1b]1;{}\x07", fb.icon_title)?;
                }
                if title_changed {
                    write!(stdout, "\x1b]2;{}\x07", fb.title)?;
                }
            }
            self.prev_title_initialized = true;
            self.prev_icon_title.clone_from(&fb.icon_title);
            self.prev_title.clone_from(&fb.title);
        }

        // Mosh models OSC 52 as terminal state. Relay each new request to the
        // attached terminal so its own clipboard policy (for example WezTerm's)
        // can handle the copy.
        if fb.clipboard_sequence != self.prev_clipboard_sequence {
            write!(stdout, "\x1b]52;c;{}\x07", fb.clipboard)?;
            self.prev_clipboard_sequence = fb.clipboard_sequence;
        }

        self.prev_cursor = (cursor_row, cursor_col);
        self.prev_cursor_visible = fb.cursor_visible;

        stdout.flush()?;
        Ok(())
    }

    /// Emit a single cell's content with appropriate styling.
    fn emit_cell(
        &self,
        stdout: &mut io::Stdout,
        cell: &Cell,
        last_fg: &mut Color,
        last_bg: &mut Color,
        last_attrs: &mut Attributes,
    ) -> io::Result<()> {
        // Update foreground color if changed
        if cell.fg != *last_fg {
            queue!(stdout, SetForegroundColor(to_crossterm_color(cell.fg)))?;
            *last_fg = cell.fg;
        }

        // Update background color if changed
        if cell.bg != *last_bg {
            queue!(stdout, SetBackgroundColor(to_crossterm_color(cell.bg)))?;
            *last_bg = cell.bg;
        }

        // Update attributes if changed
        if cell.attrs != *last_attrs {
            // Reset first, then set what's needed
            queue!(stdout, SetAttribute(Attribute::Reset))?;
            *last_fg = Color::Default;
            *last_bg = Color::Default;

            // Re-apply colors
            if cell.fg != Color::Default {
                queue!(stdout, SetForegroundColor(to_crossterm_color(cell.fg)))?;
                *last_fg = cell.fg;
            }
            if cell.bg != Color::Default {
                queue!(stdout, SetBackgroundColor(to_crossterm_color(cell.bg)))?;
                *last_bg = cell.bg;
            }

            if cell.attrs.bold {
                queue!(stdout, SetAttribute(Attribute::Bold))?;
            }
            if cell.attrs.italic {
                queue!(stdout, SetAttribute(Attribute::Italic))?;
            }
            if cell.attrs.underline {
                queue!(stdout, SetAttribute(Attribute::Underlined))?;
            }
            if cell.attrs.blink {
                queue!(stdout, SetAttribute(Attribute::SlowBlink))?;
            }
            if cell.attrs.inverse {
                queue!(stdout, SetAttribute(Attribute::Reverse))?;
            }
            if cell.attrs.invisible {
                queue!(stdout, SetAttribute(Attribute::Hidden))?;
            }
            if cell.attrs.strikethrough {
                queue!(stdout, SetAttribute(Attribute::CrossedOut))?;
            }

            *last_attrs = cell.attrs;
        }

        // Print the character
        queue!(stdout, style::Print(cell.character))?;

        Ok(())
    }

    pub fn init() -> io::Result<()> {
        terminal::enable_raw_mode()?;
        execute!(
            io::stdout(),
            EnableBracketedPaste,
            terminal::EnterAlternateScreen,
            cursor::Show,
        )?;
        Ok(())
    }

    pub fn cleanup() -> io::Result<()> {
        execute!(
            io::stdout(),
            style::ResetColor,
            cursor::Show,
            DisableBracketedPaste,
            DisableMouseCapture,
            terminal::LeaveAlternateScreen,
        )?;
        terminal::disable_raw_mode()?;
        Ok(())
    }
}

fn emit_hyperlink(
    stdout: &mut io::Stdout,
    current: &mut Option<Arc<Hyperlink>>,
    next: Option<&Arc<Hyperlink>>,
) -> io::Result<()> {
    if current.as_ref() == next {
        return Ok(());
    }
    match next {
        Some(link) => write!(stdout, "\x1b]8;{};{}\x1b\\", link.params, link.uri)?,
        None => write!(stdout, "\x1b]8;;\x1b\\")?,
    }
    *current = next.cloned();
    Ok(())
}

pub struct NotificationBar {
    message: String,
    visible: bool,
}

impl NotificationBar {
    pub fn new() -> Self {
        Self {
            message: String::new(),
            visible: false,
        }
    }

    pub fn set_message(&mut self, msg: &str) {
        self.message = msg.to_string();
        self.visible = !msg.is_empty();
    }

    pub fn clear(&mut self) {
        self.message.clear();
        self.visible = false;
    }

    pub fn apply(&self, fb: &mut Framebuffer) {
        if !self.visible || fb.height == 0 || fb.width == 0 {
            return;
        }

        if fb.cursor_row == 0 {
            fb.cursor_visible = false;
        }

        let msg_chars: Vec<char> = self.message.chars().take(fb.width).collect();

        for col in 0..fb.width {
            let cell = &mut fb.cells[0][col];
            cell.fg = Color::Indexed(7);
            cell.bg = Color::Indexed(4);
            cell.attrs = Attributes {
                bold: true,
                ..Attributes::default()
            };
            cell.character = if col < msg_chars.len() {
                msg_chars[col]
            } else {
                ' '
            };
            cell.width = 1;
            cell.hyperlink = None;
        }
    }
}
