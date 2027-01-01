//! Terminal backend wrapper that presents each frame atomically and works
//! around a ratatui VS16 rendering bug.
//!
//! # Job 1: synchronized output (DECSET 2026)
//!
//! [`Backend::draw`] frames the cell stream in the synchronized-update markers
//! (`\x1b[?2026h` … `\x1b[?2026l`), so the terminal buffers the writes and
//! presents the frame in one go instead of painting a half-drawn screen while
//! the diff stream is still arriving.  The markers go through the *same* writer
//! as the cells and nothing flushes between them, so the begin marker precedes
//! the first cell write and the end marker follows the last, all in the single
//! buffered flush `ratatui::Terminal::draw` performs.
//!
//! The markers are **unconditional, never probed**.  Both sequences are plain
//! DEC private-mode sets, so a terminal that does not implement mode 2026 ignores
//! them; and they carry meaning only as a begin/end pair around one frame, so a
//! capability query would have nothing to switch on — while a query's reply
//! would land on the input stream, where crossterm parses it as individual
//! keystrokes and types it into the user's prompt.
//!
//! # Job 2: the VS16 reserved-cell workaround
//!
//! `ratatui` 0.30.2 (via `ratatui-core` 0.1.2 and `ratatui-crossterm` 0.1.2)
//! draws any row containing an emoji-presentation sequence that carries a
//! variation selector (U+FE0F — `❤️`, `♀️`, `♂️`, `1️⃣`, `⚕️`, `❄️`, `🚀️`, …)
//! one column to the right of where it should be, and can leave a glyph from
//! the previous frame behind on the vacated columns.  Two upstream defects
//! combine:
//!
//! 1. `ratatui-core`'s buffer diff deliberately re-emits a wide VS16 cluster's
//!    reserved trailing cell (to clear terminals that render the cluster one
//!    column wide).
//! 2. `ratatui-crossterm`'s `draw` decides whether to emit a `MoveTo` by
//!    comparing the next cell coordinate with `last_pos.x + 1`, ignoring the
//!    width of the symbol it just printed.  After printing a two-column
//!    grapheme the real cursor sits at `x + 2`, so the reserved cell's write
//!    lands one column too far right, and every later write on the row
//!    inherits the offset.
//!
//! Both are fixed on ratatui `main` (PRs #2686 and #2721), but no released
//! crate carries the fix yet.  Until one does, wrapping the
//! crossterm backend and dropping that single reserved cell restores correct
//! cursor positioning: with the reserved cell gone, the following cell is no
//! longer judged contiguous, so the backend emits the `MoveTo` it needs.
//!
//! The one behavioural trade-off, inherited by dropping the reserved cell, is
//! that a terminal which renders these clusters one column wide (rather than
//! two) may keep a stale glyph in the column the reserved cell would have
//! cleared.  That is the pre-#2686 behaviour for that narrow terminal class,
//! and far less disruptive than the universal one-column row shift this wrapper
//! removes.  Delete this module — and its wiring in `connection` — when the
//! workspace resolves a release carrying both fixes: `ratatui-core` 0.1.3
//! (#2686, the buffer-diff change) and `ratatui-crossterm` 0.1.3 (#2721, the
//! backend change), or any later versions.  The synchronized-output framing is
//! independent of that workaround and survives its removal.

use ratatui::backend::{Backend, ClearType, CrosstermBackend, WindowSize};
use ratatui::buffer::{Cell, CellWidth};
use ratatui::layout::{Position, Size};
use std::io::{self, Write};

/// The begin marker of a synchronized update (DECSET 2026): the terminal
/// buffers the screen writes that follow until the matching end marker, so one
/// frame is presented atomically instead of half-drawn.
const SYNC_BEGIN: &str = "\x1b[?2026h";

/// The end marker of a synchronized update (DECRST 2026), releasing everything
/// written since [`SYNC_BEGIN`] for display.
const SYNC_END: &str = "\x1b[?2026l";

/// The [`Backend`] the TUI drives: a crossterm backend writing to stdout,
/// wrapped to frame each frame as a synchronized update and to suppress the
/// VS16 reserved-cell artifact (see the module docs).
pub(crate) type TuiBackend = WideGlyphSafeBackend<io::Stdout>;

/// A [`CrosstermBackend`] wrapper with two jobs (see the module docs): it frames
/// each frame's cell stream as a terminal synchronized update, and it filters
/// the reserved trailing cell of a VS16 emoji cluster out of that stream.
///
/// Implements [`Backend`] by delegating everything to the inner backend and
/// only rewriting [`Backend::draw`]'s cell stream; also forwards [`Write`] so
/// the caller's `crossterm::execute!` calls on `backend_mut()` keep working
/// unchanged.  Generic over the writer so both behaviours can be unit-tested
/// against a capturing `Vec<u8>`.
pub(crate) struct WideGlyphSafeBackend<W: Write>(CrosstermBackend<W>);

impl<W: Write> WideGlyphSafeBackend<W> {
    /// Wrap a crossterm backend over `writer`.
    pub(crate) fn new(writer: W) -> Self {
        Self(CrosstermBackend::new(writer))
    }
}

impl<W: Write> Write for WideGlyphSafeBackend<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        // Disambiguate from `Backend::flush` (which both `CrosstermBackend` and
        // this wrapper implement).
        Write::flush(&mut self.0)
    }
}

impl<W: Write> Backend for WideGlyphSafeBackend<W> {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        // Synchronized update: the begin marker goes out through the SAME
        // writer as the cells, before the first of them, and the end marker
        // after the last — all buffered, with no flush in between, so
        // `Terminal::draw`'s flush presents the whole pair at once.  A
        // terminal without mode 2026 simply ignores both sequences.
        self.0.write_all(SYNC_BEGIN.as_bytes())?;
        let drawn = self.0.draw(SuppressVs16Continuation {
            inner: content,
            prev: None,
        });
        // Emit the end marker even when the cell stream errored: an unterminated
        // synchronized update would leave the terminal buffering everything
        // written after it.  `drawn.and(ended)` reports the draw error first when
        // both fail, so a broken frame still surfaces its cause.
        let ended = self.0.write_all(SYNC_END.as_bytes());
        drawn.and(ended)
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        self.0.hide_cursor()
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        self.0.show_cursor()
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        self.0.get_cursor_position()
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        self.0.set_cursor_position(position)
    }

    fn clear(&mut self) -> io::Result<()> {
        self.0.clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        self.0.clear_region(clear_type)
    }

    fn append_lines(&mut self, n: u16) -> io::Result<()> {
        self.0.append_lines(n)
    }

    fn size(&self) -> io::Result<Size> {
        self.0.size()
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        self.0.window_size()
    }

    fn flush(&mut self) -> io::Result<()> {
        // Disambiguate from `Write::flush` (which both `CrosstermBackend` and
        // this wrapper implement).
        Backend::flush(&mut self.0)
    }
}

/// Iterator adapter over a backend's `(x, y, cell)` diff stream that drops the
/// reserved trailing cells emitted right after a wide grapheme.
///
/// A cell is dropped only when it is a *blank* cell lying strictly inside the
/// column span of a previously emitted cell that is at least two columns wide —
/// the exact shape of the VS16 reserved cell(s) (`x + 1 .. x + width`).  Any
/// other cell (including a genuine narrow cell that happens to follow a wide
/// one, as the diff's "shrinking wide glyph" path emits, and any cell off the
/// wide glyph's row) is passed through untouched, so nothing but a reserved cell
/// is ever removed.
struct SuppressVs16Continuation<I> {
    inner: I,
    /// `(x, y, width)` of the last cell that was actually yielded.
    prev: Option<(u16, u16, u16)>,
}

impl<'a, I> Iterator for SuppressVs16Continuation<I>
where
    I: Iterator<Item = (u16, u16, &'a Cell)>,
{
    type Item = (u16, u16, &'a Cell);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let (x, y, cell) = self.inner.next()?;
            // A reserved cell of a wide grapheme: blank, on the same row as, and
            // strictly inside the column span of, a previously emitted wide
            // cell.  `prev` is deliberately left pointing at that wide cell, so
            // the first real cell past its span still compares against it and is
            // emitted (forcing the backend's `MoveTo`).
            if let Some((prev_x, prev_y, prev_width)) = self.prev
                && prev_width >= 2
                && y == prev_y
                && x > prev_x
                && x < prev_x.saturating_add(prev_width)
                && cell.symbol().chars().all(char::is_whitespace)
            {
                continue;
            }
            self.prev = Some((x, y, cell.cell_width()));
            return Some((x, y, cell));
        }
    }
}

#[cfg(test)]
mod tests;
