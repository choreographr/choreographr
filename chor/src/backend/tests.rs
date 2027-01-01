use super::*;
use std::sync::{Arc, Mutex};

/// Run a synthetic `(x, y, cell)` stream through the adapter and return the
/// x-coordinates it yields.
fn filtered_xs(cells: &[(&'static str, u16)]) -> Vec<u16> {
    // Own the cells so the iterator can borrow them; each entry is
    // `(symbol, x)` on row 0.
    let owned: Vec<Cell> = cells.iter().map(|(symbol, _)| Cell::new(symbol)).collect();
    let stream = owned
        .iter()
        .zip(cells)
        .map(|(cell, (_, x))| (*x, 0u16, cell));
    SuppressVs16Continuation {
        inner: stream,
        prev: None,
    }
    .map(|(x, _, _)| x)
    .collect()
}

#[test]
fn drops_reserved_cell_after_a_vs16_wide_cluster() {
    // ❤️ (U+2764 U+FE0F) is a two-column VS16 cluster; the blank at x+1 is
    // its reserved trailing cell and must be dropped so the next cell is no
    // longer seen as contiguous by the crossterm backend.
    let xs = filtered_xs(&[("\u{2764}\u{fe0f}", 0), (" ", 1), ("x", 2)]);
    assert_eq!(xs, vec![0, 2]);
}

#[test]
fn keeps_a_narrow_cell_that_follows_a_wide_glyph() {
    // The diff's "shrinking wide glyph" path emits a real narrow cell right
    // after a previous-frame wide cell; only *blank* cells are the reserved
    // continuation, so this one is kept.
    let xs = filtered_xs(&[("\u{2764}\u{fe0f}", 0), ("x", 1), ("y", 2)]);
    assert_eq!(xs, vec![0, 1, 2]);
}

#[test]
fn keeps_a_blank_cell_that_is_not_adjacent_to_a_wide_glyph() {
    // A plain blank cell after a narrow cell is ordinary content.
    let xs = filtered_xs(&[("a", 0), (" ", 1)]);
    assert_eq!(xs, vec![0, 1]);
}

#[test]
fn keeps_a_non_blank_cell_adjacent_to_a_wide_glyph() {
    // A wide non-VS16 glyph (e.g. CJK) followed by content two columns over
    // is the normal, already-correct case; nothing is dropped.
    let xs = filtered_xs(&[("字", 0), ("b", 2)]);
    assert_eq!(xs, vec![0, 2]);
}

#[test]
fn keeps_a_blank_cell_on_a_different_row_from_a_wide_glyph() {
    // A blank at the head of the next row is not inside the wide glyph's
    // span, so it is content, not a reserved cell.
    let wide = Cell::new("\u{2764}\u{fe0f}");
    let blank = Cell::new(" ");
    let stream = vec![(0u16, 0u16, &wide), (0u16, 1u16, &blank)];
    let xs: Vec<u16> = SuppressVs16Continuation {
        inner: stream.into_iter(),
        prev: None,
    }
    .map(|(x, _, _)| x)
    .collect();
    assert_eq!(xs, vec![0, 0]);
}

/// A `Write` sink whose bytes are readable from every clone, so a backend
/// built over it can be inspected after `draw`.
#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("capture lock").extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// End-to-end guard over the *real* `CrosstermBackend` and a *real* buffer
/// diff (the exact path `Terminal::draw` drives), reproducing the scenario
/// from ratatui issue #2651: a row of `a`s replaced by a single `❤️`
/// (U+2764 U+FE0F, a two-column VS16 cluster).  Without the workaround the
/// reserved cell and every later cell are written with no cursor move, so the
/// whole row lands one column too far right; with it, the first cell past the
/// cluster is preceded by an explicit move to column 3 (1-based).
#[test]
fn emits_a_cursor_move_past_a_vs16_cluster_so_the_row_does_not_shift() {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::style::Style;

    let area = Rect::new(0, 0, 10, 1);
    let mut prev = Buffer::empty(area);
    prev.set_string(0, 0, "aaaaaaaaaa", Style::default());
    let mut next = Buffer::empty(area);
    next.set_string(0, 0, "\u{2764}\u{fe0f}", Style::default());

    let capture = Capture::default();
    let mut backend = WideGlyphSafeBackend::new(capture.clone());
    backend
        .draw(prev.diff_iter(&next))
        .expect("draw must succeed");

    let bytes = capture.0.lock().expect("capture lock").clone();
    let rendered = String::from_utf8_lossy(&bytes);
    assert!(
        rendered.contains("\u{1b}[1;3H"),
        "the cell after the cluster must be preceded by a cursor move to \
         column 3, otherwise the row shifts right; got {rendered:?}"
    );
}

/// Draw `next` as a diff against a blank buffer and return the captured
/// bytes as a string.
fn draw_diff(next: &ratatui::buffer::Buffer) -> String {
    let prev = ratatui::buffer::Buffer::empty(next.area);
    let capture = Capture::default();
    let mut backend = WideGlyphSafeBackend::new(capture.clone());
    backend
        .draw(prev.diff_iter(next))
        .expect("draw must succeed");
    let bytes = capture.0.lock().expect("capture lock").clone();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Assert that the frame's writes are framed by exactly one begin marker
/// before the first cell symbol and exactly one end marker after the last
/// one.
fn assert_sync_framed(rendered: &str, cells: &str) {
    let first_cell = rendered.find(cells).expect("cell text must be written");
    let last_cell_end = first_cell + cells.len();
    assert!(
        rendered.starts_with(SYNC_BEGIN),
        "the begin marker must precede the first cell write; got {rendered:?}"
    );
    assert!(
        rendered.ends_with(SYNC_END),
        "the end marker must follow the last cell write; got {rendered:?}"
    );
    assert_eq!(
        rendered.matches(SYNC_BEGIN).count(),
        1,
        "exactly one begin marker per frame; got {rendered:?}"
    );
    assert_eq!(
        rendered.matches(SYNC_END).count(),
        1,
        "exactly one end marker per frame; got {rendered:?}"
    );
    assert!(
        first_cell > 0 && last_cell_end < rendered.len() - SYNC_END.len(),
        "the cells must sit strictly between the markers; got {rendered:?}"
    );
}

#[test]
fn frames_an_unfiltered_frame_in_a_synchronized_update() {
    use ratatui::layout::Rect;
    use ratatui::style::Style;

    // Plain ASCII: nothing is filtered out, so this pins the marker framing
    // on the ordinary path.
    let mut next = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 5, 1));
    next.set_string(0, 0, "hello", Style::default());
    assert_sync_framed(&draw_diff(&next), "hello");
}

#[test]
fn frames_a_filtered_vs16_frame_in_a_synchronized_update() {
    use ratatui::layout::Rect;
    use ratatui::style::Style;

    // The filtered path (the reserved cell dropped) is framed identically:
    // the markers wrap the cells that are actually written.
    let mut next = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 10, 1));
    next.set_string(0, 0, "\u{2764}\u{fe0f}x", Style::default());
    assert_sync_framed(&draw_diff(&next), "\u{2764}\u{fe0f}");
}

/// A fixed-size [`Backend`] over [`Capture`] that records the symbols it is
/// asked to draw and the clear operations it is asked to perform, so a real
/// `ratatui::Terminal` can be driven over it in a unit test (the real
/// crossterm backend queries the process's terminal).
struct CaptureBackend {
    capture: Capture,
    clears: Arc<Mutex<Vec<ClearType>>>,
    size: Size,
}

impl CaptureBackend {
    fn new(width: u16, height: u16) -> Self {
        Self {
            capture: Capture::default(),
            clears: Arc::new(Mutex::new(Vec::new())),
            size: Size::new(width, height),
        }
    }
}

impl Backend for CaptureBackend {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        // Concatenate the emitted symbols; the test asserts on the exact
        // string, so an empty draw is observable as an empty capture.
        for (_, _, cell) in content {
            self.capture.write_all(cell.symbol().as_bytes())?;
        }
        Ok(())
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        Ok(Position::new(0, 0))
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, _position: P) -> io::Result<()> {
        Ok(())
    }

    fn clear(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        self.clears.lock().expect("clears lock").push(clear_type);
        Ok(())
    }

    fn size(&self) -> io::Result<Size> {
        Ok(self.size)
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        Ok(WindowSize {
            columns_rows: self.size,
            pixels: Size::new(0, 0),
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Pins both halves of the mechanism the same-size resize repaint relies
/// on: `resize` on the area the terminal already has clears the screen (the
/// only thing that erases a stale glyph in a cell blank in both frames,
/// because ratatui's diff treats an empty previous cell and a blank current
/// cell as equal and skips it) and resets the back buffer (so the next
/// `draw` re-emits every unchanged non-blank cell instead of an empty diff).
#[test]
fn resize_to_the_same_area_clears_the_screen_and_reemits_unchanged_cells() {
    use ratatui::Terminal;
    use ratatui::layout::Rect;

    // Wider than the text so the trailing blank cells exercise the cell a
    // diff skips: only the clear can erase stale content there.
    let area = Rect::new(0, 0, 8, 1);
    let backend = CaptureBackend::new(area.width, area.height);
    let capture = backend.capture.clone();
    let clears = Arc::clone(&backend.clears);
    let mut terminal = Terminal::new(backend).expect("terminal");

    let draw = |terminal: &mut Terminal<CaptureBackend>| {
        terminal
            .draw(|frame| {
                frame.render_widget("hello!", frame.area());
            })
            .expect("draw must succeed");
    };
    let take = || -> String {
        let mut bytes = capture.0.lock().expect("capture lock");
        let rendered = String::from_utf8_lossy(&bytes).into_owned();
        bytes.clear();
        rendered
    };

    draw(&mut terminal);
    assert_eq!(
        take(),
        "hello!",
        "the first frame writes the non-blank cells"
    );

    // Unchanged frame with no resize: ratatui's buffer diff is empty.
    draw(&mut terminal);
    assert_eq!(take(), "", "an unchanged frame writes nothing");
    assert!(
        clears.lock().expect("clears lock").is_empty(),
        "an unchanged-size draw must not clear the screen"
    );

    // Resizing to the SAME area clears the whole screen and resets the back
    // buffer; the next identical frame re-emits the non-blank cells, while
    // the trailing blank cells rely on the clear (the diff skips them).
    terminal.resize(area).expect("resize must succeed");
    assert_eq!(
        *clears.lock().expect("clears lock"),
        vec![ClearType::All],
        "a same-area resize must clear the whole screen"
    );
    draw(&mut terminal);
    assert_eq!(
        take(),
        "hello!",
        "a same-area resize must re-emit the unchanged non-blank cells"
    );
    assert_eq!(
        clears.lock().expect("clears lock").len(),
        1,
        "the following draw's autoresize must not clear a second time"
    );
}
