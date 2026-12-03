//! Portable geometry and reading state shared by the native Search and Archive surfaces.

/// Left edge of the page content. The owning shell draws navigation beside this window.
pub(crate) const SIDEBAR: i32 = 0;
pub(crate) const SEARCH_TOOLBAR_TOP: i32 = 132;
pub(crate) const SEARCH_TOOLBAR_HEIGHT: i32 = 32;
const RESULT_TOP: i32 = 196;
const CARD_HEIGHT: i32 = 72;
const CARD_GAP: i32 = 8;
const SCROLL_GUTTER: i32 = 20;

#[derive(Clone, Copy)]
pub(crate) struct Bounds {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Bounds {
    pub(crate) fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }
}

pub(crate) struct SearchLayout {
    pub split: bool,
    pub content: Bounds,
    pub toolbar: Option<[Bounds; 4]>,
    pub results: Option<Bounds>,
    pub preview: Option<Bounds>,
    pub foot: i32,
}

impl SearchLayout {
    pub(crate) fn from_client(w: i32, h: i32, dpi: i32, preview_open: bool) -> Self {
        let dpi = dpi.max(96);
        Self::new(w * 96 / dpi, h * 96 / dpi, preview_open)
    }

    pub(crate) fn new(w: i32, h: i32, preview_open: bool) -> Self {
        let left = SIDEBAR + 24;
        let width = (w - left - 24).max(0);
        let foot = h - 87;
        let height = (foot - 12 - RESULT_TOP).max(0);
        let split = width >= 336 + 12 + 360;
        let list_width = if split {
            ((width - 12) * 46 / 100).clamp(336, width - 12 - 360)
        } else {
            width
        };
        let show_results = split || !preview_open;
        let unit = (width - 36).max(0) / 5;
        Self {
            split,
            content: Bounds::new(left, 76, width, (foot - 76).max(0)),
            toolbar: show_results.then(|| {
                let item = |x, w| Bounds::new(x, SEARCH_TOOLBAR_TOP, w, SEARCH_TOOLBAR_HEIGHT);
                [
                    item(left, 2 * unit),
                    item(left + 2 * unit + 12, unit),
                    item(left + 3 * unit + 24, unit),
                    item(left + 4 * unit + 36, width - 4 * unit - 36),
                ]
            }),
            results: show_results.then_some(Bounds::new(left, RESULT_TOP, list_width, height)),
            preview: (split || preview_open).then(|| {
                let (x, w) = if split {
                    (left + list_width + 12, width - list_width - 12)
                } else {
                    (left, width)
                };
                Bounds::new(x, RESULT_TOP, w, height)
            }),
            foot,
        }
    }

    pub(crate) fn capacity(&self) -> usize {
        self.results.map_or(0, |r| {
            ((r.h + CARD_GAP) / (CARD_HEIGHT + CARD_GAP)) as usize
        })
    }

    pub(crate) fn card(&self, index: usize) -> Option<Bounds> {
        let r = self.results?;
        (index < self.capacity()).then(|| {
            Bounds::new(
                r.x,
                r.y + index as i32 * (CARD_HEIGHT + CARD_GAP),
                r.w - SCROLL_GUTTER,
                CARD_HEIGHT,
            )
        })
    }

    pub(crate) fn scrollbar(&self) -> Option<Bounds> {
        let r = self.results?;
        Some(Bounds::new(r.x + r.w - 16, r.y, 16, r.h))
    }

    pub(crate) fn hit_test(&self, x: i32, y: i32, count: usize) -> Option<usize> {
        let r = self.results?;
        if !(r.x..r.x + r.w).contains(&x) || y < r.y {
            return None;
        }
        let slot = ((y - r.y) / (CARD_HEIGHT + CARD_GAP)) as usize;
        let card = self.card(slot)?;
        (slot < count && x < card.x + card.w && y < card.y + card.h).then_some(slot)
    }
}

#[derive(Default)]
pub(crate) struct FindMatches {
    rows: Vec<usize>,
    cursor: usize,
}

impl FindMatches {
    pub(crate) fn replace<'a>(&mut self, query: &str, passages: impl Iterator<Item = &'a str>) {
        self.rows.clear();
        self.cursor = 0;
        if !query.is_empty() {
            let query = query.to_lowercase();
            self.rows.extend(
                passages
                    .enumerate()
                    .filter_map(|(i, text)| text.to_lowercase().contains(&query).then_some(i)),
            );
        }
    }

    pub(crate) fn position(&self) -> (usize, usize) {
        (
            if self.rows.is_empty() {
                0
            } else {
                self.cursor + 1
            },
            self.rows.len(),
        )
    }

    pub(crate) fn current(&self) -> Option<usize> {
        self.rows.get(self.cursor).copied()
    }

    pub(crate) fn step(&mut self, next: bool) -> Option<usize> {
        let n = self.rows.len();
        if n != 0 {
            self.cursor = if next {
                (self.cursor + 1) % n
            } else {
                (self.cursor + n - 1) % n
            };
        }
        self.current()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_geometry_switches_at_the_minimum_split_and_rejects_result_gaps() {
        let threshold = SIDEBAR + 48 + 336 + 12 + 360;
        for dpi in [96, 120, 144, 192] {
            let width = |logical| (logical * dpi + 95) / 96;
            let wide = SearchLayout::from_client(width(threshold), width(768), dpi, false);
            let result = wide.results.unwrap();
            let preview = wide.preview.unwrap();
            assert_eq!((result.x, result.w), (SIDEBAR + 24, 336));
            assert_eq!(preview.x - (result.x + result.w), 12);
            assert_eq!(preview.w, 360);
            let toolbar = wide.toolbar.unwrap();
            assert!(toolbar[0].y >= 124 && toolbar[0].y + toolbar[0].h < result.y);
            assert_eq!(toolbar[0].x, wide.content.x);
            assert_eq!(toolbar[3].x + toolbar[3].w, wide.content.x + wide.content.w);
            let row = wide.card(0).unwrap();
            assert_eq!(wide.hit_test(row.x, row.y, 4), Some(0));
            assert_eq!(wide.hit_test(row.x, row.y + row.h, 4), None);
            assert_eq!(wide.hit_test(result.x + result.w, row.y, 4), None);
            assert_eq!(wide.hit_test(preview.x, row.y, 4), None);
            assert_eq!(wide.hit_test(wide.scrollbar().unwrap().x, row.y, 4), None);
            let last = wide.card(wide.capacity() - 1).unwrap();
            assert!(last.y + last.h <= wide.foot - 12);
            assert!(wide.card(wide.capacity()).is_none());
            assert!(!SearchLayout::from_client(width(threshold - 1), width(768), dpi, false).split);
            let narrow = SearchLayout::from_client(width(700), width(600), dpi, true);
            assert!(!narrow.split && narrow.results.is_none() && narrow.preview.is_some());
            let list = SearchLayout::from_client(width(700), width(600), dpi, false);
            assert!(list.results.is_some() && list.preview.is_none() && list.toolbar.is_some());
            let full = SearchLayout::from_client(width(1366), width(768), dpi, true);
            assert!(full.results.is_some() && full.preview.is_some());
        }
    }

    #[test]
    fn find_counts_distinct_literal_passages_and_wraps() {
        let texts = [
            "? Édit ? édit",
            "an édit without punctuation",
            "? ÉDIT",
            "? édit again",
        ];
        let mut find = FindMatches::default();
        find.replace("? édit", texts.into_iter());
        assert_eq!(find.position(), (1, 3));
        assert_eq!(find.current(), Some(0));
        assert_eq!(find.step(false), Some(3));
        assert_eq!(find.position(), (3, 3));
        assert_eq!(find.step(true), Some(0));
        assert_eq!(find.step(true), Some(2));
        find.replace("missing", texts.into_iter());
        assert_eq!(find.position(), (0, 0));
        assert_eq!(find.step(true), None);
        find.replace("", texts.into_iter());
        assert_eq!(find.position(), (0, 0));
    }
}
