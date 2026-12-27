use super::{attention::ActionFilter, display::Display, facets::StatusFilter, layout};
use tern_sdk::{Key, ui, wire::Edit};

/// Kept separately for each tab, including the caret and selected row.
#[derive(Clone, Default)]
pub(super) struct Filters {
    pub selected: String,
    pub status: String,
    pub mode: String,
    pub polling: String,
    pub trigger: String,
    pub statuses: StatusFilter,
    pub action: ActionFilter,
    pub repo: String,
    pub worker: String,
    pub display: Display,
    pub screen: &'static str,
    pub narrow: bool,
    pub expanded: bool,
    query: LineInput,
    needle: String,
}

impl Filters {
    pub fn matches<'a>(&self, fields: impl IntoIterator<Item = &'a str>) -> bool {
        self.needle.is_empty()
            || fields.into_iter().any(|s| {
                if s.is_ascii() {
                    s.as_bytes()
                        .windows(self.needle.len())
                        .any(|w| w.eq_ignore_ascii_case(self.needle.as_bytes()))
                } else {
                    s.to_lowercase().contains(&self.needle)
                }
            })
    }

    pub fn text(&self) -> &str {
        self.query.text()
    }

    pub fn caret(&self) -> usize {
        self.query.caret()
    }

    pub fn set_text(&mut self, text: &str) {
        if self.query.replace(0, self.query.text.len(), text) {
            self.needle = text.trim().to_lowercase();
        }
    }

    pub fn table(&self, table: ui::Table<()>) -> ui::Table<()> {
        self.display.table(table)
    }

    pub fn toolbar(
        &self,
        mut page: ui::Col<()>,
        placeholder: &str,
        shown: usize,
        total: usize,
        controls: Option<ui::Row<()>>,
        chips: Vec<ui::Button<()>>,
    ) -> ui::Col<()> {
        let search = ui::input()
            .key("search")
            .placeholder(placeholder)
            .aria(placeholder)
            .keys(["/"])
            .min(ui::Bound::w(ui::Extent::Ch(20.)))
            .clear(true)
            .icon(ui::Icon::Search)
            .text(self.text())
            .cursor(self.caret())
            .grow(1.);
        let mut bar = layout::toolbar()
            .key("filters")
            .child(search)
            .child(ui::badge(format!("{shown} / {total}")).title("Shown / total in this view"));
        let mut details = None;
        if let Some(controls) = controls {
            if self.narrow {
                bar = bar.child(
                    ui::button(if self.expanded {
                        "Hide filters"
                    } else {
                        "Filters"
                    })
                    .key("filters-more")
                    .icon(ui::Icon::Sliders)
                    .on_click(()),
                );
                if self.expanded {
                    details = Some(controls);
                }
            } else {
                bar = bar.child(controls);
            }
        }
        if chips.is_empty() && !self.text().is_empty() {
            bar = bar.child(layout::reset_filters());
        }
        page = page.child(bar).children(details);
        if !chips.is_empty() {
            page = page.child(
                layout::toolbar()
                    .key("chips")
                    .children(chips)
                    .child(layout::reset_filters()),
            );
        }
        page
    }

    pub fn clear(&mut self) {
        self.query.clear();
        self.needle.clear();
    }

    pub fn key(&mut self, key: &Key) {
        if self.query.key(key) {
            self.needle = self.text().trim().to_lowercase();
        }
    }

    pub fn edit(&mut self, edit: &Edit) {
        if self.query.edit(edit) {
            self.needle = self.text().trim().to_lowercase();
        }
    }
}

/// A single-line Tern field. The native editor counts UTF-16 units, Rust slices bytes.
#[derive(Clone, Default, PartialEq)]
pub(super) struct LineInput {
    text: String,
    cursor: usize,
}

impl From<&str> for LineInput {
    fn from(text: &str) -> Self {
        Self {
            text: text.into(),
            cursor: text.len(),
        }
    }
}

fn byte_at(text: &str, units: usize) -> Option<usize> {
    let mut used = 0;
    for (byte, ch) in text.char_indices() {
        if used == units {
            return Some(byte);
        }
        used += ch.len_utf16();
        if used > units {
            return None;
        }
    }
    (used == units).then_some(text.len())
}

impl LineInput {
    pub(super) fn text(&self) -> &str {
        &self.text
    }

    pub(super) fn caret(&self) -> usize {
        self.text[..self.cursor].encode_utf16().count()
    }

    pub(super) fn clear(&mut self) -> bool {
        self.replace(0, self.text.len(), "")
    }

    fn replace(&mut self, start: usize, end: usize, text: &str) -> bool {
        let changed = &self.text[start..end] != text;
        if changed {
            self.text.replace_range(start..end, text);
        }
        self.cursor = start + text.len();
        changed
    }

    pub(super) fn edit(&mut self, edit: &Edit) -> bool {
        if edit.len != self.text.encode_utf16().count() || edit.from > edit.to {
            return false;
        }
        let Some((start, end)) = byte_at(&self.text, edit.from).zip(byte_at(&self.text, edit.to))
        else {
            return false;
        };
        let after = edit.from + edit.text.encode_utf16().count();
        let cursor = if edit.cursor < edit.from {
            byte_at(&self.text[..start], edit.cursor)
        } else if edit.cursor <= after {
            byte_at(&edit.text, edit.cursor - edit.from).map(|byte| start + byte)
        } else {
            byte_at(&self.text[end..], edit.cursor - after)
                .map(|byte| start + edit.text.len() + byte)
        };
        let Some(cursor) = cursor else { return false };
        let changed = self.replace(start, end, &edit.text);
        self.cursor = cursor;
        changed
    }

    pub(super) fn key(&mut self, key: &Key) -> bool {
        let at = self.cursor;
        match key.name.as_str() {
            "left" | "backspace" => {
                let before = self.text[..at]
                    .char_indices()
                    .next_back()
                    .map_or(0, |(i, _)| i);
                if key.name == "backspace" {
                    return self.replace(before, at, "");
                }
                self.cursor = before;
            }
            "right" | "delete" => {
                let after = at + self.text[at..].chars().next().map_or(0, char::len_utf8);
                if key.name == "delete" {
                    return self.replace(at, after, "");
                }
                self.cursor = after;
            }
            "home" => self.cursor = 0,
            "end" => self.cursor = self.text.len(),
            _ if key.is("ctrl+u") => return self.clear(),
            _ => {
                let typed = if key.name == "paste" {
                    key.text
                        .as_deref()
                        .map(|text| text.trim_end_matches(['\r', '\n']))
                } else {
                    key.typed()
                };
                if let Some(text) = typed {
                    return self.replace(at, at, text);
                }
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ime_replacement_preserves_the_caret_after_a_non_bmp_character() {
        let mut f = Filters::default();
        f.edit(&Edit {
            text: "𠮷野".into(),
            cursor: 3,
            ..Default::default()
        });
        f.edit(&Edit {
            len: 3,
            from: 2,
            to: 3,
            text: "田".into(),
            cursor: 3,
            ..Default::default()
        });
        assert!(f.matches(["𠮷田"]));
        assert!(!f.matches(["𠮷野"]));
        f.key(&Key::named("backspace"));
        assert!(f.matches(["𠮷野"]));
        assert!(!f.matches(["田"]));
    }
}
