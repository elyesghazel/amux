//! Binary split tree for the panes of one workspace.

use std::path::Path;

use ratatui::layout::Rect;
use serde::{Deserialize, Serialize};

pub type PaneId = u32;

/// Default workspace labels follow the most recently focused pane.
pub fn workspace_name(
    index: usize,
    name: Option<&str>,
    pane: Option<(Option<&Path>, &str)>,
) -> String {
    if let Some(name) = name {
        return name.to_string();
    }
    let Some((cwd, title)) = pane else {
        return format!("workspace {}", index + 1);
    };
    match cwd {
        Some(cwd) => {
            let path = crate::config::shorten_path(cwd);
            if path == "~" {
                path
            } else {
                cwd.file_name()
                    .map_or(path, |name| name.to_string_lossy().into_owned())
            }
        }
        None => title.to_string(),
    }
}

pub fn inner(r: Rect) -> Rect {
    Rect {
        x: r.x + 1,
        y: r.y + 1,
        width: r.width.saturating_sub(2),
        height: r.height.saturating_sub(2),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Split {
    /// Side by side (a | b)
    Horizontal,
    /// Stacked (a over b)
    Vertical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Dir {
    Left,
    Right,
    Up,
    Down,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Node {
    Leaf(PaneId),
    Split {
        split: Split,
        ratio: f32,
        a: Box<Node>,
        b: Box<Node>,
    },
}

impl Node {
    pub fn panes(&self, out: &mut Vec<PaneId>) {
        match self {
            Node::Leaf(p) => out.push(*p),
            Node::Split { a, b, .. } => {
                a.panes(out);
                b.panes(out);
            }
        }
    }

    pub fn contains(&self, id: PaneId) -> bool {
        match self {
            Node::Leaf(p) => *p == id,
            Node::Split { a, b, .. } => a.contains(id) || b.contains(id),
        }
    }

    pub fn rects(&self, area: Rect, out: &mut Vec<(PaneId, Rect)>) {
        match self {
            Node::Leaf(p) => out.push((*p, area)),
            Node::Split { split, ratio, a, b } => {
                let (ra, rb) = split_rect(area, *split, *ratio);
                a.rects(ra, out);
                b.rects(rb, out);
            }
        }
    }

    /// Replace leaf `target` with a split of (target, new).
    pub fn split(&mut self, target: PaneId, new: PaneId, split: Split) -> bool {
        match self {
            Node::Leaf(p) if *p == target => {
                *self = Node::Split {
                    split,
                    ratio: 0.5,
                    a: Box::new(Node::Leaf(target)),
                    b: Box::new(Node::Leaf(new)),
                };
                true
            }
            Node::Leaf(_) => false,
            Node::Split { a, b, .. } => a.split(target, new, split) || b.split(target, new, split),
        }
    }

    /// Remove a leaf. Returns None if the tree is now empty.
    pub fn remove(self, target: PaneId) -> Option<Node> {
        match self {
            Node::Leaf(p) if p == target => None,
            Node::Leaf(_) => Some(self),
            Node::Split { split, ratio, a, b } => match (a.remove(target), b.remove(target)) {
                (Some(a), Some(b)) => Some(Node::Split {
                    split,
                    ratio,
                    a: Box::new(a),
                    b: Box::new(b),
                }),
                (Some(n), None) | (None, Some(n)) => Some(n),
                (None, None) => None,
            },
        }
    }

    /// Set the ratio of the split at `path`: one `a` or `b` per step down from
    /// this node. False when the path does not end on a split.
    pub fn set_ratio(&mut self, path: &str, ratio: f32) -> bool {
        if !ratio.is_finite() {
            return false;
        }
        let mut node = self;
        for step in path.chars() {
            node = match (node, step) {
                (Node::Split { a, .. }, 'a') => a,
                (Node::Split { b, .. }, 'b') => b,
                _ => return false,
            };
        }
        match node {
            Node::Split { ratio: r, .. } => {
                *r = ratio.clamp(0.1, 0.9);
                true
            }
            Node::Leaf(_) => false,
        }
    }

    /// Move the border of the nearest matching split around `target`.
    pub fn resize(&mut self, target: PaneId, dir: Dir, step: f32) -> bool {
        let want = match dir {
            Dir::Left | Dir::Right => Split::Horizontal,
            Dir::Up | Dir::Down => Split::Vertical,
        };
        match self {
            Node::Leaf(_) => false,
            Node::Split { split, ratio, a, b } => {
                // Deepest match first, so the closest border moves.
                if a.contains(target) && a.resize(target, dir, step) {
                    return true;
                }
                if b.contains(target) && b.resize(target, dir, step) {
                    return true;
                }
                if *split == want && (a.contains(target) || b.contains(target)) {
                    let d = match dir {
                        Dir::Left | Dir::Up => -step,
                        Dir::Right | Dir::Down => step,
                    };
                    *ratio = (*ratio + d).clamp(0.1, 0.9);
                    return true;
                }
                false
            }
        }
    }
}

pub fn split_rect(area: Rect, split: Split, ratio: f32) -> (Rect, Rect) {
    match split {
        Split::Horizontal => {
            let wa = ((area.width as f32) * ratio).round() as u16;
            let wa = wa.clamp(1.min(area.width), area.width.saturating_sub(1).max(1));
            (
                Rect { width: wa, ..area },
                Rect {
                    x: area.x + wa,
                    width: area.width - wa,
                    ..area
                },
            )
        }
        Split::Vertical => {
            let ha = ((area.height as f32) * ratio).round() as u16;
            let ha = ha.clamp(1.min(area.height), area.height.saturating_sub(1).max(1));
            (
                Rect { height: ha, ..area },
                Rect {
                    y: area.y + ha,
                    height: area.height - ha,
                    ..area
                },
            )
        }
    }
}

/// The pane you land on when moving `dir` from `from`.
pub fn neighbor(rects: &[(PaneId, Rect)], from: PaneId, dir: Dir) -> Option<PaneId> {
    let (_, cur) = rects.iter().find(|(p, _)| *p == from)?;
    let (cx, cy) = (
        cur.x as i32 + cur.width as i32 / 2,
        cur.y as i32 + cur.height as i32 / 2,
    );
    rects
        .iter()
        .filter(|(p, _)| *p != from)
        .filter_map(|(p, r)| {
            let overlap_v = (r.y as i32) < (cur.y + cur.height) as i32
                && (r.y + r.height) as i32 > cur.y as i32;
            let overlap_h =
                (r.x as i32) < (cur.x + cur.width) as i32 && (r.x + r.width) as i32 > cur.x as i32;
            let ok = match dir {
                Dir::Left => r.x + r.width <= cur.x && overlap_v,
                Dir::Right => r.x >= cur.x + cur.width && overlap_v,
                Dir::Up => r.y + r.height <= cur.y && overlap_h,
                Dir::Down => r.y >= cur.y + cur.height && overlap_h,
            };
            if !ok {
                return None;
            }
            let (rx, ry) = (
                r.x as i32 + r.width as i32 / 2,
                r.y as i32 + r.height as i32 / 2,
            );
            Some((*p, (rx - cx).abs() + (ry - cy).abs()))
        })
        .min_by_key(|(_, d)| *d)
        .map(|(p, _)| p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_remove_neighbor() {
        let mut n = Node::Leaf(1);
        assert!(n.split(1, 2, Split::Horizontal));
        assert!(n.split(2, 3, Split::Vertical));
        let mut r = vec![];
        n.rects(Rect::new(0, 0, 100, 40), &mut r);
        assert_eq!(r.len(), 3);
        assert_eq!(neighbor(&r, 1, Dir::Right), Some(2));
        assert_eq!(neighbor(&r, 2, Dir::Down), Some(3));
        assert_eq!(neighbor(&r, 3, Dir::Left), Some(1));
        assert!(n.resize(3, Dir::Up, 0.1));
        let n = n.remove(2).unwrap();
        let mut ps = vec![];
        n.panes(&mut ps);
        assert_eq!(ps, vec![1, 3]);
        assert!(n.remove(1).unwrap().remove(3).is_none());
    }

    #[test]
    fn set_ratio_follows_the_path_and_clamps() {
        let mut n = Node::Leaf(1);
        n.split(1, 2, Split::Horizontal);
        n.split(2, 3, Split::Vertical);
        let ratio = |n: &Node, path: &str| {
            let mut node = n;
            for step in path.chars() {
                let Node::Split { a, b, .. } = node else {
                    panic!("leaf")
                };
                node = if step == 'a' { a } else { b };
            }
            match node {
                Node::Split { ratio, .. } => *ratio,
                Node::Leaf(_) => panic!("leaf"),
            }
        };
        assert!(n.set_ratio("", 0.3));
        assert!(n.set_ratio("b", 0.95));
        assert_eq!(ratio(&n, ""), 0.3);
        assert_eq!(ratio(&n, "b"), 0.9);
        assert!(!n.set_ratio("a", 0.5), "a leaf has no ratio");
        assert!(!n.set_ratio("bb", 0.5));
        assert!(!n.set_ratio("x", 0.5));
        assert!(!n.set_ratio("", f32::NAN));
        assert_eq!(ratio(&n, ""), 0.3);
    }
}
