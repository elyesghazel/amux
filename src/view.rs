//! Client-owned terminal parser and scrollback position for a pane.

use crate::proto::PaneMeta;

pub struct PaneView {
    pub parser: vt100::Parser,
    pub scroll: usize,
    pub meta: PaneMeta,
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
        }
    }

    pub fn apply_meta(&mut self, meta: PaneMeta) {
        if self.meta.size != meta.size {
            let (rows, cols) = meta.size;
            self.parser
                .set_size(rows.try_into().unwrap(), cols.try_into().unwrap());
        }
        self.meta = meta;
    }

    pub fn reset_parser(&mut self, rows: u16, cols: u16) {
        self.parser = vt100::Parser::new(
            rows.max(1).try_into().unwrap(),
            cols.max(1).try_into().unwrap(),
            self.meta.scrollback,
        );
        self.scroll = 0;
    }

    pub fn app_cursor(&self) -> bool {
        self.parser.screen().application_cursor()
    }

    pub fn title(&self) -> &str {
        &self.meta.title
    }
}
