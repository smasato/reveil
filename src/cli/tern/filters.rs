use tern_sdk::{Key, ui, wire::Edit};

/// Kept separately for each tab, including the caret and selected row.
#[derive(Default)]
pub(super) struct Filters {
    pub selected: String,
    pub status: String,
    pub repo: String,
    query: String,
    needle: String,
    cursor: usize,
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

    pub fn bar(&self, placeholder: &str, shown: usize, total: usize) -> ui::Row<()> {
        let search = ui::input()
            .key("search")
            .placeholder(placeholder)
            .clear(true)
            .text(&self.query)
            .cursor(self.query[..self.cursor].encode_utf16().count())
            .grow(1.);
        ui::row()
            .key("filters")
            .gap("sm")
            .wrap(true)
            .child(search)
            .child(ui::text(format!("{shown} / {total}")).tone(ui::Tone::Muted))
    }

    pub fn clear(&mut self) {
        self.query.clear();
        self.needle.clear();
        self.cursor = 0;
    }

    pub fn key(&mut self, key: &Key) {
        let prev = self.query[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i);
        let next = self.query[self.cursor..]
            .chars()
            .next()
            .map_or(self.cursor, |c| self.cursor + c.len_utf8());
        match key.name.as_str() {
            "home" => self.cursor = 0,
            "end" => self.cursor = self.query.len(),
            "left" => self.cursor = prev,
            "right" => self.cursor = next,
            "backspace" => {
                self.query.replace_range(prev..self.cursor, "");
                self.cursor = prev;
            }
            "delete" => self.query.replace_range(self.cursor..next, ""),
            _ if key.is("ctrl+u") => return self.clear(),
            _ => {
                let text = if key.name == "paste" {
                    key.text.as_deref()
                } else {
                    key.typed()
                };
                if let Some(text) = text {
                    self.query.insert_str(self.cursor, text);
                    self.cursor += text.len();
                }
            }
        }
        self.needle = self.query.trim().to_lowercase();
    }

    pub fn edit(&mut self, edit: &Edit) {
        // Native IME edits address UTF-16 code units, unlike Rust string offsets.
        let mut units: Vec<_> = self.query.encode_utf16().collect();
        if edit.len != units.len() || edit.from > edit.to || edit.to > units.len() {
            return;
        }
        units.splice(edit.from..edit.to, edit.text.encode_utf16());
        if let Ok(query) = String::from_utf16(&units)
            && let Some(prefix) = units.get(..edit.cursor)
            && let Ok(prefix) = String::from_utf16(prefix)
        {
            self.cursor = prefix.len();
            self.needle = query.trim().to_lowercase();
            self.query = query;
        }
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
