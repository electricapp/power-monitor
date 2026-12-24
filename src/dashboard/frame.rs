//! The dashboard's output buffer: one allocation, repainted in place.
//!
//! Rows write straight into this buffer, which keeps its capacity across
//! repaints, and the whole frame leaves in a single `write`. A repaint
//! therefore costs no allocations and one syscall.

use super::theme::{Palette, pal};

/// Capacity the buffer starts at, so the first frame does not grow it either.
pub(crate) const INITIAL_CAPACITY: usize = 8192;

/// Padding source, sliced rather than built per row. Wider than any box the
/// dashboard draws.
const SPACES: &str = "                                                                                                                        ";

/// Horizontal rule source, sliced by character.
const DASHES: &str = "────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────";

/// `─` is three bytes, so `n` characters is `n * DASH_LEN` bytes.
const DASH_LEN: usize = '─'.len_utf8();

pub(crate) struct Frame {
    buf: String,
    /// Byte offset where the current row's content began, for width padding.
    content_start: usize,
}

impl Frame {
    pub(crate) fn new() -> Self {
        Self {
            buf: String::with_capacity(INITIAL_CAPACITY),
            content_start: 0,
        }
    }

    /// Start a frame at the top-left, keeping the buffer's capacity.
    pub(crate) fn begin(&mut self) {
        self.buf.clear();
        self.buf.push_str(pal().home);
    }

    /// Append a literal without going through the formatting machinery.
    pub(crate) fn push_str(&mut self, s: &str) {
        self.buf.push_str(s);
    }

    pub(crate) fn push(&mut self, c: char) {
        self.buf.push(c);
    }

    /// Remember where the frame currently ends, to measure what follows.
    pub(crate) fn mark(&self) -> usize {
        self.buf.len()
    }

    /// Visible columns written since `mark`.
    pub(crate) fn width_since(&self, mark: usize) -> usize {
        visual_len(self.buf.get(mark..).unwrap_or_default())
    }

    /// Shorten what was written since `mark` to at most `cols` columns, ending
    /// it in `…`. For plain text only: it would cut an escape sequence in half.
    pub(crate) fn clip_since(&mut self, mark: usize, cols: usize) {
        if self.width_since(mark) <= cols {
            return;
        }
        let text = self.buf.get(mark..).unwrap_or_default();
        let keep = text
            .char_indices()
            .nth(cols.saturating_sub(1))
            .map_or(0, |(i, _)| i);
        self.buf.truncate(mark + keep);
        if cols > 0 {
            self.buf.push('…');
        }
    }

    /// Append `n` spaces.
    pub(crate) fn pad(&mut self, n: usize) {
        self.buf
            .push_str(SPACES.get(..n.min(SPACES.len())).unwrap_or(SPACES));
    }

    /// Append `n` rule characters.
    pub(crate) fn rule(&mut self, n: usize) {
        let bytes = (n * DASH_LEN).min(DASHES.len());
        self.buf.push_str(DASHES.get(..bytes).unwrap_or(DASHES));
    }

    /// Open a boxed row: erase whatever the last frame left on this line, then
    /// draw the left border. Content written after this is measured by
    /// [`Frame::close_row`].
    pub(crate) fn open_row(&mut self) {
        let Palette {
            erase_line,
            dim,
            reset,
            ..
        } = pal();
        self.buf.push_str(erase_line);
        self.buf.push_str(dim);
        self.buf.push('│');
        self.buf.push_str(reset);
        self.content_start = self.buf.len();
    }

    /// Close a boxed row: pad the content out to `inner` visible columns and
    /// draw the right border.
    pub(crate) fn close_row(&mut self, inner: usize) {
        let Palette { dim, reset, .. } = pal();
        let vlen = visual_len(self.buf.get(self.content_start..).unwrap_or_default());
        self.pad(inner.saturating_sub(vlen));
        self.buf.push_str(dim);
        self.buf.push('│');
        self.buf.push_str(reset);
        self.buf.push('\n');
    }

    /// A blank row inside the border.
    pub(crate) fn empty_row(&mut self, inner: usize) {
        self.open_row();
        self.close_row(inner);
    }

    /// A full-width horizontal rule inside the box: `│──────│`.
    pub(crate) fn rule_row(&mut self, inner: usize) {
        let Palette {
            erase_line,
            dim,
            reset,
            ..
        } = pal();
        self.buf.push_str(erase_line);
        self.buf.push_str(dim);
        self.buf.push('│');
        self.rule(inner);
        self.buf.push('│');
        self.buf.push_str(reset);
        self.buf.push('\n');
    }

    /// The frame as written so far. Renderers write; only tests read back.
    #[cfg(test)]
    pub(crate) fn as_str(&self) -> &str {
        &self.buf
    }

    /// Write the whole frame with one syscall, rather than one per row.
    pub(crate) fn flush(&self, out: &mut impl std::io::Write) {
        out.write_all(self.buf.as_bytes()).ok();
        out.flush().ok();
    }
}

impl std::fmt::Write for Frame {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.buf.push_str(s);
        Ok(())
    }
}

/// Visual (terminal column) length of a string, ignoring ANSI CSI escape
/// sequences. Handles multi-byte UTF-8 correctly for the characters we use
/// (°, █, ░, box-draw).
pub(crate) fn visual_len(s: &str) -> usize {
    let b = s.as_bytes();
    let mut len = 0usize;
    let mut i = 0usize;
    while i < b.len() {
        let byte = b.get(i).copied().unwrap_or(0);
        if byte == 0x1b && b.get(i + 1) == Some(&b'[') {
            // CSI sequence: advance past \x1b[ then skip until final byte.
            i += 2;
            while i < b.len() && !b.get(i).copied().unwrap_or(0).is_ascii_alphabetic() {
                i += 1;
            }
            i += 1;
        } else {
            // Count only UTF-8 leading bytes (not continuation bytes 10xxxxxx).
            if byte & 0xC0 != 0x80 {
                len += 1;
            }
            i += 1;
        }
    }
    len
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alloc_meter::measure;

    #[test]
    fn visual_len_ignores_escapes() {
        assert_eq!(visual_len("\x1b[32mok\x1b[0m"), 2);
        assert_eq!(visual_len("plain"), 5);
        assert_eq!(visual_len("46°C"), 4);
        assert_eq!(visual_len("███░░░"), 6);
    }

    /// The padding and rule sources are sliced, not built, so they must be at
    /// least as wide as any box the dashboard draws.
    #[test]
    fn slice_sources_cover_the_box() {
        assert!(SPACES.len() >= super::super::INNER);
        assert!(DASHES.chars().count() >= super::super::INNER);
        assert!(SPACES.is_ascii(), "SPACES is byte-sliced");
    }

    #[test]
    fn rule_slices_on_a_char_boundary() {
        let mut f = Frame::new();
        f.rule(5);
        assert_eq!(f.as_str().chars().count(), 5);
        assert!(f.as_str().chars().all(|c| c == '─'));
    }

    #[test]
    fn clip_since_shortens_only_what_does_not_fit() {
        for (cols, want) in [(5, "> héllo"), (4, "> hél…"), (1, "> …"), (0, "> ")] {
            let mut f = Frame::new();
            f.push_str("> ");
            let mark = f.mark();
            f.push_str("héllo");
            f.clip_since(mark, cols);
            assert_eq!(f.as_str(), want, "clipped to {cols}");
        }
    }

    /// Width of the frame's single rendered line, excluding its newline.
    fn line_width(f: &Frame) -> usize {
        visual_len(f.as_str().trim_end_matches('\n'))
    }

    #[test]
    fn close_row_pads_to_the_box_width() {
        let mut f = Frame::new();
        f.open_row();
        f.push_str("abc");
        f.close_row(10);
        assert_eq!(line_width(&f), 12, "10 inner plus two borders");
    }

    /// Content wider than the box must not wrap the padding around; it clips
    /// to zero pad instead.
    #[test]
    fn close_row_never_negative_pads() {
        let mut f = Frame::new();
        f.open_row();
        f.push_str("0123456789abcdef");
        f.close_row(4);
        assert_eq!(line_width(&f), 18);
    }

    /// Every kind of row is exactly the same width, or the box has a ragged
    /// edge somewhere down its length.
    #[test]
    fn every_row_kind_is_the_same_width() {
        let inner = super::super::INNER;
        let mut plain = Frame::new();
        plain.open_row();
        plain.push_str("content");
        plain.close_row(inner);

        let mut blank = Frame::new();
        blank.empty_row(inner);

        let mut ruled = Frame::new();
        ruled.rule_row(inner);

        assert_eq!(line_width(&plain), inner + 2);
        assert_eq!(line_width(&blank), inner + 2);
        assert_eq!(line_width(&ruled), inner + 2);
    }

    /// Counts `write` calls reaching the underlying descriptor.
    struct CountingWriter {
        writes: usize,
        sunk: usize,
    }

    impl std::io::Write for CountingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.writes += 1;
            self.sunk += buf.len();
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A frame leaves in one `write`, whatever its line count. Writing rows
    /// individually through a line-buffered stdout costs one syscall per line.
    #[test]
    fn a_frame_is_a_single_write() {
        let mut f = Frame::new();
        f.begin();
        for _ in 0..20 {
            f.open_row();
            f.push_str("a row");
            f.close_row(56);
        }

        let mut counter = CountingWriter { writes: 0, sunk: 0 };
        f.flush(&mut counter);
        assert_eq!(counter.writes, 1, "a frame must be one write");
        assert_eq!(counter.sunk, f.as_str().len());
        assert_eq!(
            f.as_str().matches('\n').count(),
            20,
            "twenty lines went out in that one write"
        );
    }

    /// `begin` reuses the buffer rather than reallocating it, which is what
    /// makes a steady-state repaint allocation-free.
    #[test]
    fn begin_reuses_the_buffer() {
        // Built outside `measure`, so the tally covers only the refill.
        let old = "x".repeat(512);
        let new = "y".repeat(512);

        let mut f = Frame::new();
        f.begin();
        f.push_str(&old);

        let ((), stats) = measure(|| {
            f.begin();
            f.push_str(&new);
        });
        assert_eq!(stats.count, 0, "refilling the buffer must not allocate");
        assert!(f.as_str().ends_with('y'));
        assert!(!f.as_str().contains('x'), "stale bytes survived begin");
    }

    #[test]
    fn writing_a_row_allocates_nothing() {
        let mut f = Frame::new();
        f.begin();
        f.open_row();
        f.push_str("warm the buffer");
        f.close_row(56);

        let ((), stats) = measure(|| {
            f.begin();
            f.open_row();
            f.push_str("second pass");
            f.close_row(56);
            f.rule_row(56);
            f.empty_row(56);
        });
        assert_eq!(stats.count, 0, "row writers must not allocate");
    }
}
