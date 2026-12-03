//! Client-owned terminal parser and scrollback position for a pane.

use crate::proto::{PaneMeta, Resume};

pub struct PaneView {
    pub parser: vt100::Parser,
    pub scroll: usize,
    pub meta: PaneMeta,
    position: Option<Resume>,
    snapshot: Option<(Resume, u16, u16)>,
}

impl PaneView {
    pub fn new(meta: PaneMeta) -> Self {
        let (rows, cols) = meta.size;
        Self {
            parser: vt100::Parser::new(
                rows.try_into().unwrap(),
                cols.try_into().unwrap(),
                meta.scrollback,
            ),
            scroll: 0,
            meta,
            position: None,
            snapshot: None,
        }
    }

    pub fn apply_meta(&mut self, meta: PaneMeta) {
        self.meta = meta;
    }

    fn reset_parser(&mut self, rows: u16, cols: u16) {
        self.parser = vt100::Parser::new(
            rows.max(1).try_into().unwrap(),
            cols.max(1).try_into().unwrap(),
            self.meta.scrollback,
        );
        self.scroll = 0;
    }

    pub fn resume(&self) -> Option<Resume> {
        self.position
    }

    pub fn cancel_snapshot(&mut self) {
        self.snapshot = None;
    }

    pub fn begin_snapshot(&mut self, position: Resume, rows: u16, cols: u16) {
        self.snapshot = Some((position, rows, cols));
    }

    pub fn apply_snapshot(&mut self, offset: u64, bytes: &[u8]) {
        if let Some((position, rows, cols)) = self.snapshot.take()
            && position.offset == offset
        {
            self.reset_parser(rows, cols);
            self.parser.process(bytes);
            self.position = Some(position);
        }
    }

    pub fn resize(&mut self, epoch: u32, rows: u16, cols: u16) {
        if let Some(position) = &mut self.position {
            let size = (rows.max(1), cols.max(1));
            let (current_rows, current_cols) = self.parser.screen().size();
            if size != (current_rows.get(), current_cols.get()) {
                self.parser
                    .set_size(size.0.try_into().unwrap(), size.1.try_into().unwrap());
            }
            position.epoch = epoch;
        }
    }

    /// Returns false on a gap. Request a snapshot before consuming more output.
    pub fn apply_output(&mut self, offset: u64, bytes: &[u8]) -> bool {
        let Some(position) = &mut self.position else {
            return true;
        };
        if self.snapshot.is_some() || offset <= position.offset {
            return true;
        }
        let unread = offset - position.offset;
        if unread > bytes.len() as u64 {
            self.position = None;
            return false;
        }
        self.parser.process(&bytes[bytes.len() - unread as usize..]);
        position.offset = offset;
        true
    }

    pub fn app_cursor(&self) -> bool {
        self.parser.screen().application_cursor()
    }

    pub fn title(&self) -> &str {
        &self.meta.title
    }
}

#[cfg(test)]
mod tests {
    use crate::proto::AgentState;

    use super::*;

    #[test]
    fn drops_duplicate_output_and_applies_only_the_unseen_suffix_of_an_overlap() {
        let mut view = PaneView::new(PaneMeta {
            id: 1,
            title: String::new(),
            name: None,
            cwd: None,
            branch: None,
            project: None,
            fg: String::new(),
            ring: None,
            working: false,
            exited: None,
            last_message: None,
            parent: None,
            state: AgentState::Working,
            size: (8, 24),
            scrollback: 20,
            agent: None,
        });
        view.begin_snapshot(
            Resume {
                epoch: 2,
                offset: 100,
            },
            8,
            24,
        );
        view.apply_snapshot(100, b"start");
        assert!(view.apply_output(100, b"dropped"));
        assert!(view.apply_output(102, b"ab"));
        assert!(view.apply_output(102, b"ab"));
        assert!(view.apply_output(104, b"bcd"));
        assert_eq!(view.parser.screen().contents(), "startabcd");
        assert_eq!(
            view.resume(),
            Some(Resume {
                epoch: 2,
                offset: 104
            })
        );
        assert!(!view.apply_output(106, b"x"));
        assert_eq!(view.resume(), None);
        assert_eq!(view.parser.screen().contents(), "startabcd");
    }
}
