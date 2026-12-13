use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{borrow::Cow, cmp::Reverse, collections::BTreeMap};
use tern_sdk::{
    Event,
    ui::{self, Icon, SelectOption, Tone},
};

const TABLE_ROLE: &str = "display-table";
const DENSITY: &str = "display-density";
const TABLE: &str = "display-table-picker";
const RESET_TABLE: &str = "display-reset-table-";
const RESET: &str = "display-reset";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Display {
    density: Density,
    tables: BTreeMap<String, TableSettings>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct TableSettings {
    order: Vec<String>,
    columns: BTreeMap<String, ColumnSettings>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct ColumnSettings {
    hidden: bool,
    width: Width,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Density {
    Compact,
    #[default]
    Standard,
    Comfortable,
}

impl Density {
    const CHOICES: [Self; 3] = [Self::Compact, Self::Standard, Self::Comfortable];

    fn label(self) -> &'static str {
        match self {
            Self::Compact => "Compact",
            Self::Standard => "Standard",
            Self::Comfortable => "Comfortable",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Width {
    #[default]
    Default,
    Natural,
    Narrow,
    Medium,
    Wide,
}

impl Width {
    const CHOICES: [Self; 5] = [
        Self::Default,
        Self::Natural,
        Self::Narrow,
        Self::Medium,
        Self::Wide,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Default => "Default",
            Self::Natural => "Natural",
            Self::Narrow => "Narrow",
            Self::Medium => "Medium",
            Self::Wide => "Wide",
        }
    }

    fn relative(self) -> bool {
        matches!(self, Self::Narrow | Self::Medium | Self::Wide)
    }

    fn share(self) -> Option<f64> {
        match self {
            Self::Default => None,
            Self::Natural => Some(0.),
            Self::Narrow => Some(1.),
            Self::Medium => Some(2.),
            Self::Wide => Some(4.),
        }
    }
}

impl Display {
    pub fn table(&self, table: ui::Table<()>) -> ui::Table<()> {
        let table = table.role(TABLE_ROLE);
        if self.tables.is_empty() {
            return table;
        }
        // SDK 0.2 exposes node props read-only. Move the builder through Node
        // and replace just its columns, leaving rows and handlers in place.
        let node = ui::Node::from(table);
        let Some(settings) = table_key(&node).and_then(|key| self.tables.get(key.as_ref())) else {
            return node.into();
        };
        let Some(source) = node.props().get("cols").and_then(Value::as_array) else {
            return node.into();
        };
        let resolved = resolve(source, Some(settings));
        if resolved.iter().enumerate().all(|(index, column)| {
            index == column.index && column.settings == ColumnSettings::default()
        }) {
            return node.into();
        }

        let mut columns = Vec::with_capacity(resolved.len());
        let mut relative = false;
        let mut growing = 0;
        let mut anchor = None;
        for column in resolved.into_iter().filter(|col| !col.settings.hidden) {
            let built = column.build();
            relative |= column.settings.width.relative();
            if built.grow.is_some_and(|share| share > 0.) {
                growing += 1;
            } else if column.settings.width == Width::Default {
                let rank = (built.priority.unwrap_or_default(), Reverse(column.index));
                if anchor.is_none_or(|(_, best)| rank > best) {
                    anchor = Some((columns.len(), rank));
                }
            }
            columns.push(built);
        }
        // One grow column gets all spare width regardless of its share. Let a
        // default column share that space, without overriding Natural widths.
        if relative
            && growing == 1
            && let Some((index, _)) = anchor
        {
            columns[index].grow = Width::Medium.share();
        }
        ui::Table::from(node).cols(columns)
    }

    pub fn css(&self) -> &'static str {
        // Don't change the region's line height or table row padding: native
        // table virtualization computes offsets from that fixed stride.
        match self.density {
            Density::Standard => "",
            Density::Compact => {
                "
.sf-col[data-role='dashboard-body'] { row-gap: 4px; --sf-inner-gap: 6px; }
.sf-row[data-id$='.filters'], .sf-row[data-id$='.chips'] { gap: 4px; }
.sf-table[data-role='display-table'] .sf-tbl > .head .sf-tbl-h { font-size: 10.5px; }
.sf-table[data-role='display-table'] .sf-tbl-body .sf-tbl-c.c-text { font-size: 12px; line-height: var(--sf-lh); }
"
            }
            Density::Comfortable => {
                "
.sf-col[data-role='dashboard-body'] { row-gap: 16px; --sf-inner-gap: 12px; }
.sf-row[data-id$='.filters'], .sf-row[data-id$='.chips'] { gap: 10px; }
.sf-table[data-role='display-table'] { margin-block: 4px; }
.sf-table[data-role='display-table'] .sf-tbl > .head .sf-tbl-h { font-size: 13px; }
.sf-table[data-role='display-table'] .sf-tbl-body .sf-tbl-c.c-text { font-size: 14px; line-height: var(--sf-lh); }
"
            }
        }
    }
}

fn table_key(node: &ui::Node<()>) -> Option<Cow<'_, str>> {
    let key = node.props().get("key")?;
    match key {
        Value::String(key) if !key.is_empty() => Some(Cow::Borrowed(key)),
        Value::Number(key) => Some(Cow::Owned(key.to_string())),
        _ => None,
    }
}

struct ResolvedColumn<'a> {
    source: &'a Value,
    id: &'a str,
    index: usize,
    settings: ColumnSettings,
}

fn resolve<'a>(source: &'a [Value], settings: Option<&TableSettings>) -> Vec<ResolvedColumn<'a>> {
    let mut columns: Vec<_> = source
        .iter()
        .enumerate()
        .filter_map(|(index, source)| {
            let id = string(source, "id")?;
            Some(ResolvedColumn {
                source,
                id,
                index,
                settings: settings
                    .and_then(|table| table.columns.get(id).copied())
                    .unwrap_or_default(),
            })
        })
        .collect();
    if let Some(settings) = settings.filter(|table| !table.order.is_empty()) {
        // Removed ids disappear; new ids follow the saved order in source order.
        columns.sort_by_key(|col| {
            settings
                .order
                .iter()
                .position(|id| id == col.id)
                .unwrap_or(usize::MAX)
        });
    }
    if columns.iter().all(|col| col.settings.hidden)
        && let Some(first) = columns.first_mut()
    {
        first.settings.hidden = false;
    }
    columns
}

impl ResolvedColumn<'_> {
    fn build(&self) -> ui::Column {
        let source = self.source;
        ui::Column {
            id: self.id.to_owned(),
            head: source.get("head").and_then(header_text),
            align: string(source, "align").map(ui::TextAlign::from),
            truncate: string(source, "truncate").map(ui::Truncate::from),
            priority: source.get("priority").and_then(Value::as_f64),
            grow: self
                .settings
                .width
                .share()
                .or_else(|| source.get("grow").and_then(Value::as_f64)),
            mono: source.get("mono").and_then(Value::as_bool),
            sortable: source.get("sortable").and_then(Value::as_bool),
        }
    }

    fn label(&self) -> String {
        let label = match self.source.get("head") {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Array(spans)) => spans.iter().filter_map(span_text).collect(),
            _ => String::new(),
        };
        if label.trim().is_empty() {
            self.id.to_owned()
        } else {
            label
        }
    }
}

fn string<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value.get(field).and_then(Value::as_str)
}

fn span_text(span: &Value) -> Option<&str> {
    span.as_str().or_else(|| string(span, "t"))
}

fn header_text(head: &Value) -> Option<ui::Text> {
    match head {
        Value::String(text) => Some(text.into()),
        Value::Array(spans) => Some(ui::Text::Spans(
            spans
                .iter()
                .filter_map(|span| {
                    Some(ui::Span {
                        t: span_text(span)?.to_owned(),
                        s: string(span, "s").map(str::to_owned),
                        fx: string(span, "fx").map(ui::Fx::from),
                        href: string(span, "href").map(str::to_owned),
                        cite: span
                            .get("cite")
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter_map(|cite| {
                                Some(ui::Cite {
                                    href: string(cite, "href")?.to_owned(),
                                    title: string(cite, "title").map(str::to_owned),
                                    n: cite
                                        .get("n")
                                        .and_then(Value::as_u64)
                                        .and_then(|n| u32::try_from(n).ok()),
                                    site: string(cite, "site").map(str::to_owned),
                                    snippet: string(cite, "snippet").map(str::to_owned),
                                })
                            })
                            .collect(),
                    })
                })
                .collect(),
        )),
        _ => None,
    }
}

struct EditableColumn {
    id: String,
    label: String,
    index: usize,
    settings: ColumnSettings,
}

struct EditableTable {
    key: String,
    label: String,
    columns: Vec<EditableColumn>,
}

impl EditableTable {
    fn reordered(&self) -> bool {
        !self.columns.is_sorted_by_key(|column| column.index)
    }

    fn customized(&self) -> bool {
        self.reordered()
            || self
                .columns
                .iter()
                .any(|col| col.settings != ColumnSettings::default())
    }

    fn reset(&mut self) {
        self.columns.sort_unstable_by_key(|column| column.index);
        for column in &mut self.columns {
            column.settings = ColumnSettings::default();
        }
    }

    fn visible(&self) -> usize {
        self.columns
            .iter()
            .filter(|col| !col.settings.hidden)
            .count()
    }

    fn share_peers(&self) -> usize {
        self.columns
            .iter()
            .filter(|col| !col.settings.hidden && col.settings.width != Width::Natural)
            .count()
    }
}

pub(super) struct Editor {
    // Off-screen tables retain their settings until an explicit display reset.
    draft: Display,
    tables: Vec<EditableTable>,
    active: usize,
}

impl Editor {
    pub fn open(view: &ui::View<()>, current: &Display) -> Self {
        let mut editor = Self {
            draft: current.clone(),
            tables: Vec::new(),
            active: 0,
        };
        for node in view.regions().into_iter().flatten() {
            editor.collect(node);
        }
        editor
    }

    fn collect(&mut self, node: &ui::Node<()>) {
        if node.props().get("hidden").and_then(Value::as_bool) == Some(true) {
            return;
        }
        if node.kind() != "table" {
            for child in node.child_nodes() {
                self.collect(child);
            }
            return;
        }
        if node.props().get("role").and_then(Value::as_str) != Some(TABLE_ROLE) {
            return;
        }
        let Some(key) = table_key(node) else { return };
        let Some(source) = node.props().get("cols").and_then(Value::as_array) else {
            return;
        };
        if self.tables.iter().any(|table| table.key == key) {
            return;
        }
        let columns: Vec<_> = resolve(source, self.draft.tables.get(key.as_ref()))
            .into_iter()
            .map(|col| EditableColumn {
                id: col.id.to_owned(),
                label: col.label(),
                index: col.index,
                settings: col.settings,
            })
            .collect();
        if !columns.is_empty() {
            self.draft.tables.remove(key.as_ref());
            let label = table_label(&key);
            self.tables.push(EditableTable {
                key: key.into_owned(),
                label,
                columns,
            });
        }
    }

    pub fn view(&self) -> ui::Overlay<()> {
        let mut sheet = ui::overlay()
            .key("display-editor")
            .head("Display settings")
            .icon(Icon::Sliders)
            .modal(true)
            .size("md")
            .child(
                ui::select()
                    .key(DENSITY)
                    .label("Density")
                    .aria("Display density")
                    .value(self.draft.density.label())
                    .options(
                        Density::CHOICES
                            .into_iter()
                            .map(|density| SelectOption::from(density.label()))
                            .collect::<Vec<_>>(),
                    ),
            );
        if let Some(table) = self.tables.get(self.active) {
            sheet = sheet.child(self.table_view(table));
        } else {
            sheet = sheet.child(ui::text("No configurable tables in this view.").tone(Tone::Muted));
        }
        let customized =
            self.draft != Display::default() || self.tables.iter().any(EditableTable::customized);
        sheet.foot(
            ui::row()
                .gap("sm")
                .wrap(true)
                .align("center")
                .justify("between")
                .child(
                    button("Reset display", RESET)
                        .variant("quiet")
                        .disabled(!customized)
                        .title("Restore standard density and default columns for this view"),
                )
                .child(
                    ui::row()
                        .gap("sm")
                        .child(button("Discard changes", "display-cancel").keys(["esc"]))
                        .child(
                            button("Apply", "display-apply")
                                .variant("primary")
                                .keys(["ctrl+enter"]),
                        ),
                ),
        )
    }

    fn table_view(&self, table: &EditableTable) -> ui::Col<()> {
        let visible = table.visible();
        let peers = table.share_peers();
        let header = ui::row().gap("sm").align("center").wrap(true);
        let header = if self.tables.len() == 1 {
            header.child(ui::text(ui::span(&table.label).style("strong")))
        } else {
            header.child(
                ui::select()
                    .key(TABLE)
                    .label("Table")
                    .aria("Table to configure")
                    .value(&table.key)
                    .options(
                        self.tables
                            .iter()
                            .map(|tab| SelectOption::new(&tab.key, &tab.label))
                            .collect::<Vec<_>>(),
                    ),
            )
        };
        let header = header
            .child(ui::badge(format!(
                "{visible} of {} shown",
                table.columns.len()
            )))
            .child(
                button("Reset table", format!("{RESET_TABLE}{}", self.active))
                    .size("sm")
                    .variant("quiet")
                    .disabled(!table.customized()),
            );
        ui::col()
            .key("display-columns")
            .gap("sm")
            .child(header)
            .child(
                ui::text("Relative widths share spare space with other columns. Narrow panes may still hide columns.")
                    .tone(Tone::Muted),
            )
            .child(ui::col().gap("xs").children(table.columns.iter().enumerate().map(
                |(position, col)| {
                    let can_share = peers > usize::from(col.settings.width != Width::Natural);
                    self.column_view(table, col, position, visible, can_share)
                },
            )))
    }

    fn column_view(
        &self,
        table: &EditableTable,
        col: &EditableColumn,
        position: usize,
        visible: usize,
        can_share: bool,
    ) -> ui::Row<()> {
        let key = |action| format!("display-{action}-{}-{}", self.active, col.index);
        let label = ui::text(&col.label).grow(1.).shrink(1.);
        let label = if col.settings.hidden {
            label.tone(Tone::Muted)
        } else {
            label
        };
        let toggle = if col.settings.hidden { "Show" } else { "Hide" };
        let toggle = button(toggle, key("visible"))
            .size("sm")
            .aria(format!("{toggle} {}", col.label));
        let toggle = if visible == 1 && !col.settings.hidden {
            toggle.disabled("Keep at least one column visible")
        } else {
            toggle
        };
        ui::row()
            .key(format!("column-{}-{}", self.active, col.index))
            .gap("sm")
            .wrap(true)
            .align("center")
            .child(label)
            .child(toggle)
            .child(
                ui::select()
                    .key(key("width"))
                    .size("sm")
                    .label("Width")
                    .aria(format!("Width of {}", col.label))
                    .value(col.settings.width.label())
                    .disabled(col.settings.hidden)
                    .options(
                        Width::CHOICES
                            .into_iter()
                            .map(|width| {
                                let option = SelectOption::from(width.label());
                                if width.relative() && !can_share {
                                    option.disabled(true)
                                } else {
                                    option
                                }
                            })
                            .collect::<Vec<_>>(),
                    ),
            )
            .child(
                button("", key("up"))
                    .size("sm")
                    .variant("quiet")
                    .icon(Icon::ArrowUp)
                    .title("Move earlier")
                    .aria(format!("Move {} earlier", col.label))
                    .disabled(position == 0),
            )
            .child(
                button("", key("down"))
                    .size("sm")
                    .variant("quiet")
                    .icon(Icon::ArrowDown)
                    .title("Move later")
                    .aria(format!("Move {} later", col.label))
                    .disabled(position + 1 == table.columns.len()),
            )
    }

    pub fn event(&mut self, event: &Event) -> bool {
        let (id, value) = match event {
            Event::Change(change) => (change.id.as_str(), Some(&change.value)),
            Event::Action(action) if action.act == "click" => (action.id.as_str(), None),
            _ => return false,
        };
        let key = id.rsplit('.').next().unwrap_or_default();
        match (key, value) {
            (DENSITY, Some(value)) => {
                let Some(density) = Density::CHOICES
                    .into_iter()
                    .find(|density| Some(density.label()) == value.as_str())
                else {
                    return false;
                };
                self.draft.density = density;
            }
            (TABLE, Some(value)) => {
                let Some(index) = self
                    .tables
                    .iter()
                    .position(|table| Some(table.key.as_str()) == value.as_str())
                else {
                    return false;
                };
                self.active = index;
            }
            (RESET, None) => {
                self.draft = Display::default();
                for table in &mut self.tables {
                    table.reset();
                }
            }
            (key, None)
                if key
                    .strip_prefix(RESET_TABLE)
                    .and_then(|index| index.parse().ok())
                    == Some(self.active) =>
            {
                if let Some(table) = self.tables.get_mut(self.active) {
                    table.reset();
                }
            }
            _ => return self.column_event(key, value),
        }
        true
    }

    fn column_event(&mut self, key: &str, value: Option<&Value>) -> bool {
        let Some((action, indices)) = key.strip_prefix("display-").and_then(|s| s.split_once('-'))
        else {
            return false;
        };
        let Some((table, column)) = indices.split_once('-') else {
            return false;
        };
        if table.parse() != Ok(self.active) {
            return false;
        }
        let (Ok(column), Some(table)) = (column.parse::<usize>(), self.tables.get_mut(self.active))
        else {
            return false;
        };
        let Some(position) = table.columns.iter().position(|col| col.index == column) else {
            return false;
        };
        let settings = table.columns[position].settings;
        match (action, value) {
            ("visible", None) => {
                if settings.hidden || table.visible() > 1 {
                    table.columns[position].settings.hidden = !settings.hidden;
                }
            }
            ("width", Some(value)) => {
                let Some(width) = Width::CHOICES
                    .into_iter()
                    .find(|width| Some(width.label()) == value.as_str())
                else {
                    return false;
                };
                if !settings.hidden
                    && (!width.relative()
                        || table.share_peers() > usize::from(settings.width != Width::Natural))
                {
                    table.columns[position].settings.width = width;
                }
            }
            ("up", None) => {
                if position > 0 {
                    table.columns.swap(position, position - 1);
                }
            }
            ("down", None) => {
                if position + 1 < table.columns.len() {
                    table.columns.swap(position, position + 1);
                }
            }
            _ => return false,
        }
        true
    }

    pub fn finish(mut self) -> Display {
        for table in self.tables {
            if !table.customized() {
                continue;
            }
            let reordered = table.reordered();
            let mut settings = TableSettings::default();
            for col in table.columns {
                match (reordered, col.settings != ColumnSettings::default()) {
                    (true, true) => {
                        settings.columns.insert(col.id.clone(), col.settings);
                        settings.order.push(col.id);
                    }
                    (true, false) => settings.order.push(col.id),
                    (false, true) => {
                        settings.columns.insert(col.id, col.settings);
                    }
                    (false, false) => {}
                }
            }
            self.draft.tables.insert(table.key, settings);
        }
        self.draft
    }
}

fn button(label: &str, key: impl Into<ui::NodeKey>) -> ui::Button<()> {
    ui::button(label).key(key).on_click(())
}

fn table_label(key: &str) -> String {
    let mut chars = key.chars();
    let mut label: String = chars
        .next()
        .into_iter()
        .flat_map(char::to_uppercase)
        .collect();
    label.extend(chars.map(|ch| match ch {
        '_' | '-' => ' ',
        _ => ch,
    }));
    label
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tern_sdk::wire::{Action, Change};

    fn fixture(key: &str) -> ui::Table<()> {
        ui::table()
            .key(key)
            .selectable(true)
            .selected("run-1")
            .sort(ui::Sort::desc("task"))
            .col(
                ui::Column::new("task", "Task")
                    .priority(9.)
                    .grow(1.)
                    .sortable(true),
            )
            .col(
                ui::Column::new("status", ui::span("Status").style("strong"))
                    .priority(7.)
                    .sortable(true),
            )
            .col(ui::Column::new("source", "Source").priority(5.))
            .row(
                ui::TableRow::new("run-1")
                    .cell("task", "Deploy")
                    .cell("status", "Passed")
                    .cell("source", "Manual"),
            )
    }

    fn column_ids(node: &ui::Node<()>) -> Vec<&str> {
        node.props()["cols"]
            .as_array()
            .unwrap()
            .iter()
            .map(|col| col["id"].as_str().unwrap())
            .collect()
    }

    fn click(key: &str) -> Event {
        Event::Action(Action {
            id: format!("layer.display-editor.controls.{key}"),
            act: "click".into(),
            ..Action::default()
        })
    }

    fn change(key: &str, value: Value) -> Event {
        Event::Change(Change {
            id: format!("layer.display-editor.controls.{key}"),
            value,
            ..Change::default()
        })
    }

    #[test]
    fn saved_columns_reconcile_by_id_without_losing_row_or_sort_state() {
        let display: Display = serde_json::from_value(json!({"tables": {"runs": {
            "order": ["removed", "source", "source", "status", "task"],
            "columns": {"task": {"hidden": true}, "status": {"width": "wide"}}
        }}}))
        .unwrap();
        let table = ui::Node::from(display.table(fixture("runs")));
        assert_eq!(column_ids(&table), ["source", "status"]);
        let props = table.props();
        let status = &props["cols"][1];
        assert_eq!(status["priority"], 7.);
        assert_eq!(status["sortable"], true);
        assert_eq!(status["head"], json!([{"t": "Status", "s": "strong"}]));
        assert_eq!(props["sort"], json!({"col": "task", "dir": "desc"}));
        assert_eq!(props["selected"], "run-1");
        assert_eq!(props["rows"][0]["id"], "run-1");
        assert_eq!(props["rows"][0]["cells"]["status"], "Passed");
    }

    #[test]
    fn explicit_widths_have_a_peer_even_when_only_one_original_column_grows() {
        let columns = |width| {
            let display: Display = serde_json::from_value(json!({"tables": {"runs": {
                "columns": {"task": {"width": width}}
            }}}))
            .unwrap();
            ui::Node::from(display.table(fixture("runs")))
        };
        let narrow = columns("narrow");
        let wide = columns("wide");
        let shares = |node: &ui::Node<()>| {
            let cols = &node.props()["cols"];
            (
                cols[0]["grow"].as_f64().unwrap(),
                cols[1]["grow"].as_f64().unwrap(),
            )
        };
        let (narrow, narrow_peer) = shares(&narrow);
        let (wide, wide_peer) = shares(&wide);
        assert!(narrow < narrow_peer && wide > wide_peer);
    }

    #[test]
    fn stored_visibility_does_not_hide_every_column_after_the_schema_changes() {
        let display: Display = serde_json::from_value(json!({"tables": {"runs": {
            "order": ["removed", "status", "task"],
            "columns": {
                "task": {"hidden": true}, "status": {"hidden": true}, "source": {"hidden": true}
            }
        }}}))
        .unwrap();
        let table = ui::Node::from(display.table(fixture("runs")));
        assert_eq!(column_ids(&table), ["status"]);
    }

    #[test]
    fn editor_keeps_independent_table_drafts_and_will_not_hide_the_last_column() {
        let default = Display::default();
        let view = ui::View::new().main(
            ui::col()
                .child(fixture("unmanaged"))
                .child(default.table(fixture("runs")))
                .child(default.table(fixture("recent"))),
        );
        let mut editor = Editor::open(&view, &default);
        assert!(!editor.event(&change(TABLE, json!("unmanaged"))));
        assert!(editor.event(&click("display-up-0-1")));
        assert!(editor.event(&click("display-visible-0-0")));
        assert!(editor.event(&click("display-visible-0-2")));
        assert!(editor.event(&click("display-visible-0-1")));
        assert!(editor.event(&click("display-visible-0-0")));
        assert!(editor.event(&change(TABLE, json!("recent"))));
        assert!(!editor.event(&click("display-visible-0-1")));
        assert!(editor.event(&click("display-visible-1-0")));
        assert!(editor.event(&click("display-reset-table-1")));

        let display = editor.finish();
        let runs = ui::Node::from(display.table(fixture("runs")));
        let recent = ui::Node::from(display.table(fixture("recent")));
        assert_eq!(column_ids(&runs), ["status", "task"]);
        assert_eq!(column_ids(&recent), ["task", "status", "source"]);
    }

    #[test]
    fn density_can_change_and_reset_without_a_table() {
        let view = ui::View::new();
        let default = Display::default();
        let mut editor = Editor::open(&view, &default);
        assert!(editor.event(&change(DENSITY, json!("Comfortable"))));
        let display = editor.finish();
        let restored: Display =
            serde_json::from_value(serde_json::to_value(&display).unwrap()).unwrap();
        assert_eq!(restored, display);
        assert_ne!(restored.css(), default.css());

        let mut editor = Editor::open(&view, &restored);
        assert!(editor.event(&click(RESET)));
        assert_eq!(editor.finish(), default);
    }
}
