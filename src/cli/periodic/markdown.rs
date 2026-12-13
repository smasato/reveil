//! The reports as Markdown, for a person to read in Japanese.
//!
//! A page shows only what its report holds and adds no figure of its own.
//! A summary is cut to its first line. Statuses, run IDs and commands stay
//! as reveil spells them, so that they can be copied.

use chrono::{DateTime, FixedOffset, Utc};
use serde_json::Value;

use super::NO_ACTION;
use crate::cli::truncate;

/// The clock a page shows instants on.
pub(super) type Clock<'a> = &'a dyn Fn(DateTime<Utc>) -> DateTime<FixedOffset>;

/// The most characters of a summary that a list shows.
const SUMMARY: usize = 160;

/// What stands for a value the report does not know.
const UNKNOWN: &str = "不明";

/// `report` as a page, with every instant on `clock`.
pub(super) fn render(report: &Value, clock: Clock<'_>) -> String {
    let mut page = Page {
        text: String::new(),
        clock,
    };
    if report["period"] == "weekly" {
        page.weekly(report);
    } else {
        page.daily(report);
    }
    page.text
}

fn rows(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn count(value: &Value) -> u64 {
    value.as_u64().unwrap_or(0)
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or(UNKNOWN)
}

/// A count in a table, where nothing is clearer than a zero.
fn tally(value: &Value) -> String {
    match count(value) {
        0 => String::new(),
        count => count.to_string(),
    }
}

/// Dollars to the cent.
fn money(dollars: f64) -> String {
    if dollars > 0.0 && dollars < 0.005 {
        "<$0.01".to_owned()
    } else {
        format!("${dollars:.2}")
    }
}

/// A cost that can be unknown, or a lower bound when `partial`.
fn cost(dollars: &Value, partial: bool) -> String {
    match dollars.as_f64() {
        Some(dollars) if partial => format!("{} 以上", money(dollars)),
        Some(dollars) => money(dollars),
        None => UNKNOWN.to_owned(),
    }
}

/// A share as a whole percentage.
fn percent(share: &Value) -> String {
    match share.as_f64() {
        Some(share) => format!("{:.0}%", share * 100.0),
        None => UNKNOWN.to_owned(),
    }
}

/// A figure that can be unknown, to one decimal.
fn figure(value: &Value) -> String {
    match value.as_f64() {
        Some(value) => format!("{value:.1}"),
        None => UNKNOWN.to_owned(),
    }
}

/// A length of time in its two largest units.
fn span(secs: f64) -> String {
    let secs = secs.max(0.0).round() as u64;
    let (days, hours, minutes) = (secs / 86_400, secs % 86_400 / 3_600, secs % 3_600 / 60);
    if days > 0 {
        format!("{days} 日 {hours} 時間")
    } else if hours > 0 {
        format!("{hours} 時間 {minutes} 分")
    } else if minutes > 0 {
        format!("{minutes} 分")
    } else {
        format!("{secs} 秒")
    }
}

/// A length of time that can be unknown.
fn lasting(secs: &Value) -> String {
    secs.as_f64().map_or_else(|| UNKNOWN.to_owned(), span)
}

/// The first line of what a run reported, cut to fit a list.
fn head(summary: &Value) -> String {
    let line = summary
        .as_str()
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    truncate(line, SUMMARY)
}

/// `text` as the cell of a table.
fn cell(text: &str) -> String {
    text.replace('|', "\\|")
}

/// What a category of `reveil attention` means.
fn category_label(category: &str) -> &str {
    match category {
        "needs_reply" => "返信待ち",
        "needs_recovery" => "復旧が必要",
        "pr_closed" => "PR が未マージでクローズ",
        "unclassified" => "状態未確認",
        "waiting_for_merge" => "マージ待ち",
        "released" => "解除済み",
        other => other,
    }
}

/// What a reason means. One without a name of its own is the wording its
/// event was saved with.
fn reason_label(reason: &str) -> &str {
    match reason {
        "preflight_empty" => "preflight: 対象なし",
        "preflight_unchanged" => "preflight: キーが前回と同じ",
        "sources_unchanged" => "sources に変更なし",
        "agent_no_changes" => "omp が変更なしと報告",
        "preflight_failed" => "preflight の失敗",
        "task_locked" => "同じタスクの run が残っていた",
        "usage_deferred" => "使用量の残りが少なく延期",
        "budget_exceeded" => "予算の上限を超過",
        "start_deadline_exceeded" => "開始期限を超過",
        "missed_interval" => "予定を見逃した",
        "early_covered" => "先取りした実行が済ませていた",
        "unrecorded" => "記録なし",
        other => other,
    }
}

fn role_label(role: &str) -> &str {
    match role {
        "main" => "本体",
        "subagent" => "サブエージェント",
        "utility" => "omp 自身",
        other => other,
    }
}

/// Whether a row of `reveil attention` asks a human to act.
fn needs_action(run: &Value) -> bool {
    run["category"]
        .as_str()
        .is_none_or(|category| !NO_ACTION.contains(&category))
}

fn failed(run: &Value) -> bool {
    matches!(
        run["status"].as_str(),
        Some("failed" | "timed_out" | "interrupted" | "unknown")
    )
}

/// One row of the table of runs by task and status.
fn outcome_row(name: &str, tally_of: &Value, statuses: &[&str], with_cost: bool) -> Vec<String> {
    let mut row = vec![
        cell(name),
        count(&tally_of["runs"]).to_string(),
        tally(&tally_of["agent_started"]),
    ];
    for status in statuses {
        row.push(tally(&tally_of["by_status"][*status]));
    }
    if with_cost {
        row.push(cost(
            &tally_of["cost_usd"],
            tally_of["cost_partial"] == true,
        ));
    }
    row
}

struct Page<'a> {
    text: String,
    clock: Clock<'a>,
}

impl Page<'_> {
    fn line(&mut self, line: &str) {
        self.text.push_str(line);
        self.text.push('\n');
    }

    /// End the paragraph, list or table before this point.
    fn gap(&mut self) {
        if !self.text.is_empty() && !self.text.ends_with("\n\n") {
            self.text.push('\n');
        }
    }

    fn heading(&mut self, level: usize, title: &str) {
        self.gap();
        self.line(&format!("{} {title}", "#".repeat(level)));
        self.text.push('\n');
    }

    fn none(&mut self) {
        self.line("なし");
    }

    /// A table whose first `names` columns hold text and the others figures.
    fn table(&mut self, head: &[&str], names: usize, rows: &[Vec<String>]) {
        self.gap();
        self.line(&format!("| {} |", head.join(" | ")));
        let rule: Vec<&str> = (0..head.len())
            .map(|column| if column < names { "---" } else { "---:" })
            .collect();
        self.line(&format!("| {} |", rule.join(" | ")));
        for row in rows {
            self.line(&format!("| {} |", row.join(" | ")));
        }
        self.text.push('\n');
    }

    /// An instant of the report on the page's clock.
    fn at(&self, value: &Value) -> String {
        match value
            .as_str()
            .and_then(|text| text.parse::<DateTime<Utc>>().ok())
        {
            Some(at) => (self.clock)(at).format("%Y-%m-%d %H:%M").to_string(),
            None => UNKNOWN.to_owned(),
        }
    }

    fn header(&mut self, title: &str, report: &Value, basis: &str) {
        self.line(&format!("# {title}"));
        self.text.push('\n');
        let zone = report["until"]
            .as_str()
            .and_then(|text| text.parse::<DateTime<Utc>>().ok())
            .map(|at| format!("UTC{}、", (self.clock)(at).offset()))
            .unwrap_or_default();
        self.line(&format!(
            "- 対象期間: {} 〜 {}（{zone}{basis}）",
            self.at(&report["since"]),
            self.at(&report["until"])
        ));
        self.line(&format!("- 作成: {}", self.at(&report["generated_at"])));
    }

    /// What a run reported, under its own line: the first line of its
    /// summary and, with `links`, what it made.
    fn said(&mut self, run: &Value, links: bool) {
        let summary = head(&run["summary"]);
        if !summary.is_empty() {
            self.line(&format!("  - {summary}"));
        }
        if links {
            for url in rows(&run["artifacts"]).iter().filter_map(Value::as_str) {
                self.line(&format!("  - {url}"));
            }
        }
    }

    /// One entry for each row of `reveil attention` in `runs`.
    fn holding<'v>(&mut self, runs: impl Iterator<Item = &'v Value>) {
        let mut any = false;
        for run in runs {
            any = true;
            let id = text(&run["run_id"]);
            let mut line = format!(
                "- {} `{id}` {}（{}）",
                text(&run["task_id"]),
                category_label(text(&run["category"])),
                text(&run["status"])
            );
            if let Some(secs) = run["waiting_secs"].as_f64() {
                line.push_str(&format!(
                    "。{} から {} 待ち",
                    self.at(&run["since"]),
                    span(secs)
                ));
            }
            if run["blocks_task"] == true {
                line.push_str("。次の実行を止めています");
            }
            let actions: Vec<String> = rows(&run["available_actions"])
                .iter()
                .filter_map(Value::as_str)
                .map(|action| format!("`reveil {action} {id}`"))
                .collect();
            if !actions.is_empty() {
                line.push_str(&format!("。操作: {}", actions.join("、")));
            }
            self.line(&line);
            self.said(run, true);
        }
        if !any {
            self.none();
        }
    }

    /// One entry for each run of `runs` that did not end well.
    fn failed<'v>(&mut self, runs: impl Iterator<Item = &'v Value>) {
        let mut any = false;
        for run in runs {
            any = true;
            let mut line = format!(
                "- {} `{}` {}",
                text(&run["task_id"]),
                text(&run["run_id"]),
                text(&run["status"])
            );
            if let Some(reason) = run["reason"].as_str() {
                line.push_str(&format!("（{}）", reason_label(reason)));
            }
            if run["blocks_task"] == true {
                line.push_str("。次の実行を止めています");
            }
            self.line(&line);
            self.said(run, false);
        }
        if !any {
            self.none();
        }
    }

    /// The occurrences that never ran, by task and reason.
    fn skipped(&mut self, groups: &[Value]) {
        for group in groups {
            self.line(&format!(
                "- {}: {} {} 件（{}）。最後は {} の予定",
                text(&group["task_id"]),
                text(&group["status"]),
                count(&group["count"]),
                reason_label(text(&group["reason"])),
                self.at(&group["last_scheduled_at"])
            ));
            self.said(group, false);
        }
        if groups.is_empty() {
            self.none();
        }
    }

    /// Runs by task and status. Tasks that only ever ended before omp with
    /// nothing to do share one line below the table.
    fn outcomes(&mut self, report: &Value, with_cost: bool) {
        let statuses: Vec<&str> = rows(&report["statuses"])
            .iter()
            .filter_map(Value::as_str)
            .collect();
        let mut head = vec!["タスク", "合計", "omp 起動"];
        head.extend(&statuses);
        if with_cost {
            head.push("費用");
        }
        let mut table = Vec::new();
        let (mut idle_tasks, mut idle_runs) = (0u64, 0u64);
        for (task, tally_of) in report["tasks"].as_object().into_iter().flatten() {
            let runs = count(&tally_of["runs"]);
            if count(&tally_of["agent_started"]) == 0
                && count(&tally_of["by_status"]["no_changes"]) == runs
            {
                idle_tasks += 1;
                idle_runs += runs;
                continue;
            }
            table.push(outcome_row(task, tally_of, &statuses, with_cost));
        }
        table.push(outcome_row(
            "合計",
            &report["overall"],
            &statuses,
            with_cost,
        ));
        self.table(&head, 1, &table);
        if idle_tasks > 0 {
            self.line(&format!(
                "- omp を起動せず no_changes だけだったタスク: {idle_tasks} 件、合計 {idle_runs} 回（表では省略）"
            ));
        }
    }

    /// Why runs ended without changes or never ran.
    fn reasons(&mut self, reasons: &Value) {
        let mut any = false;
        for (status, counts) in reasons.as_object().into_iter().flatten() {
            any = true;
            let parts: Vec<String> = counts
                .as_object()
                .into_iter()
                .flatten()
                .map(|(reason, runs)| format!("{} {} 件", reason_label(reason), count(runs)))
                .collect();
            self.line(&format!("- {status}: {}", parts.join("、")));
        }
        if !any {
            self.none();
        }
    }

    /// What a cost leaves out, when it leaves something out.
    fn unread(&mut self, cost: &Value) {
        let missing = count(&cost["sessions_missing"]);
        if missing > 0 {
            self.line(&format!(
                "- 会話記録がない run: {missing} 件（その費用は不明）"
            ));
        }
        let unreadable = count(&cost["sessions_unreadable"]);
        if unreadable > 0 {
            self.line(&format!(
                "- 読めなかった会話記録: {unreadable} 件（その費用は不明）"
            ));
        }
        let unpriced = count(&cost["unpriced_requests"]);
        if unpriced > 0 {
            self.line(&format!(
                "- 価格のない応答: {unpriced} 件（合計に入っていません）"
            ));
        }
    }

    fn daily(&mut self, report: &Value) {
        self.header("reveil 日次レポート", report, "最初の結果が出た時刻で集計");
        let attention = rows(&report["attention"]["runs"]);

        self.heading(2, "人の対応が要るもの");
        self.heading(3, "対応待ちの run（現在）");
        self.holding(attention.iter().filter(|run| needs_action(run)));
        self.heading(3, "期間内に失敗した run");
        self.failed(rows(&report["results"]).iter().filter(|run| failed(run)));
        self.heading(3, "期間内に実行されなかった予定");
        self.skipped(rows(&report["skipped"]));

        self.heading(2, "できたもの");
        self.heading(3, "成果物");
        let artifacts = rows(&report["artifacts"]);
        for artifact in artifacts {
            let resumed = if artifact["resumed"] == true {
                "、再開後"
            } else {
                ""
            };
            self.line(&format!(
                "- {} `{}`（{}{resumed}）: {}",
                text(&artifact["task_id"]),
                text(&artifact["run_id"]),
                text(&artifact["status"]),
                text(&artifact["url"])
            ));
        }
        if artifacts.is_empty() {
            self.none();
        }
        self.heading(3, "マージ待ち（現在）");
        self.holding(
            attention
                .iter()
                .filter(|run| run["category"] == "waiting_for_merge"),
        );
        self.heading(3, "再開して終わった run");
        let resumed = rows(&report["resumed"]);
        for run in resumed {
            self.line(&format!(
                "- {} `{}`: {} → {}",
                text(&run["task_id"]),
                text(&run["run_id"]),
                text(&run["previous_status"]),
                text(&run["status"])
            ));
            self.said(run, false);
        }
        if resumed.is_empty() {
            self.none();
        }

        self.heading(2, "件数");
        let overall = &report["overall"];
        let (runs, started) = (count(&overall["runs"]), count(&overall["agent_started"]));
        self.line(&format!(
            "- 期間内に最初の結果が出た run: {runs} 件（omp を起動 {started} 件、起動なし {} 件）",
            runs.saturating_sub(started)
        ));
        let active = &report["active"];
        let tasks: Vec<&str> = rows(&active["tasks"])
            .iter()
            .filter_map(Value::as_str)
            .collect();
        let mut line = format!(
            "- 実行中か実行待ちの run（現在）: {} 件",
            count(&active["count"])
        );
        if !tasks.is_empty() {
            line.push_str(&format!("（{}）", tasks.join("、")));
        }
        self.line(&line);
        self.outcomes(report, false);
        self.heading(3, "理由の内訳");
        self.reasons(&report["reasons"]);

        self.heading(2, "費用");
        let spent = &report["cost"];
        self.line(&format!(
            "- 期間内の応答の合計: {}（応答 {} 件）",
            cost(&spent["cost_usd"], spent["partial"] == true),
            count(&spent["requests"])
        ));
        self.unread(spent);
    }

    fn weekly(&mut self, report: &Value) {
        self.header("reveil 週次レポート", report, "予定の時刻で集計");

        self.heading(2, "タスク別の結果");
        let overall = &report["overall"];
        let (runs, started) = (count(&overall["runs"]), count(&overall["agent_started"]));
        self.line(&format!(
            "- 期間内の予定: {runs} 件（omp を起動 {started} 件、起動なし {} 件）",
            runs.saturating_sub(started)
        ));
        self.outcomes(report, true);
        self.heading(3, "理由の内訳");
        self.reasons(&report["reasons"]);

        self.heading(2, "費用");
        self.costs(&report["cost"]);

        self.heading(2, "preflight の取りこぼし");
        self.waste(&report["no_change_waste"]);

        self.heading(2, "人の対応待ち");
        self.asked(&report["attention"]);

        self.heading(2, "失敗と実行されなかった予定");
        self.failures(&report["failures"]);

        self.heading(2, "前の期間との比較");
        self.compared(report);

        self.heading(2, "今後 7 日の負荷予測");
        self.forecast(&report["forecast"]);
    }

    /// What the week cost: in all, by role and model, by task, and the
    /// costliest runs.
    fn costs(&mut self, spent: &Value) {
        self.line(&format!(
            "- 合計: {}（会話記録 {} 件のうち {} 件を読み取り、応答 {} 件）",
            cost(&spent["cost_usd"], spent["partial"] == true),
            count(&spent["sessions"]),
            count(&spent["sessions_read"]),
            count(&spent["requests"])
        ));
        if let Some(mean) = spent["per_session_usd"].as_f64() {
            self.line(&format!("- 読み取れた会話記録 1 件あたり: {}", money(mean)));
        }
        self.unread(spent);
        let roles: Vec<String> = spent["roles"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, paid)| count(&paid["requests"]) > 0)
            .map(|(role, paid)| {
                format!(
                    "{} {}（{}）",
                    role_label(role),
                    cost(&paid["cost_usd"], false),
                    percent(&paid["share"])
                )
            })
            .collect();
        if !roles.is_empty() {
            self.line(&format!("- 役割別: {}", roles.join("、")));
        }

        let models: Vec<Vec<String>> = rows(&spent["models"])
            .iter()
            .map(|paid| {
                vec![
                    role_label(text(&paid["role"])).to_owned(),
                    cell(text(&paid["model"])),
                    count(&paid["requests"]).to_string(),
                    cost(&paid["cost_usd"], false),
                    percent(&paid["share"]),
                ]
            })
            .collect();
        if !models.is_empty() {
            self.heading(3, "役割とモデル別");
            self.table(&["役割", "モデル", "応答数", "費用", "割合"], 2, &models);
        }

        let tasks: Vec<Vec<String>> = rows(&spent["tasks"])
            .iter()
            .map(|task| {
                vec![
                    cell(text(&task["task_id"])),
                    cost(&task["cost_usd"], task["partial"] == true),
                    percent(&task["share"]),
                    format!(
                        "{} / {}",
                        count(&task["sessions_read"]),
                        count(&task["sessions"])
                    ),
                    cost(&task["per_session_usd"], false),
                ]
            })
            .collect();
        if !tasks.is_empty() {
            self.heading(3, "タスク別（多い順）");
            self.table(
                &["タスク", "費用", "割合", "読めた会話記録", "1 件あたり"],
                1,
                &tasks,
            );
        }

        let top = rows(&spent["top_runs"]);
        if !top.is_empty() {
            self.heading(3, "費用の多い run");
            for run in top {
                self.line(&format!(
                    "- {} `{}` {}: {}",
                    text(&run["task_id"]),
                    text(&run["run_id"]),
                    text(&run["status"]),
                    cost(&run["cost_usd"], false)
                ));
                self.said(run, false);
            }
        }
    }

    /// The runs that started omp only to report no changes.
    fn waste(&mut self, waste: &Value) {
        let runs = count(&waste["runs"]);
        if runs == 0 {
            self.none();
            return;
        }
        self.line(&format!(
            "- omp を起動して no_changes で終えた run: {runs} 件、{}",
            cost(&waste["cost_usd"], waste["partial"] == true)
        ));
        let tasks: Vec<Vec<String>> = rows(&waste["tasks"])
            .iter()
            .map(|task| {
                vec![
                    cell(text(&task["task_id"])),
                    count(&task["runs"]).to_string(),
                    count(&task["agent_started"]).to_string(),
                    cost(&task["cost_usd"], task["partial"] == true),
                ]
            })
            .collect();
        self.table(&["タスク", "件数", "omp 起動", "費用"], 1, &tasks);
    }

    /// The runs of the week that waited for a human, and what holds a task
    /// now.
    fn asked(&mut self, attention: &Value) {
        let asked = count(&attention["asked"]);
        self.line(&format!(
            "- 期間内の予定で人の対応待ちになった run: {asked} 件（うち継続中 {} 件）",
            count(&attention["open"])
        ));
        if asked > 0 {
            self.line(&format!(
                "- 待ち時間の合計: {}（人 {}、マージ {}、記録から分類できないもの {}）",
                lasting(&attention["wait_secs"]),
                lasting(&attention["human_wait_secs"]),
                lasting(&attention["merge_wait_secs"]),
                lasting(&attention["unclassified_wait_secs"])
            ));
        }
        for run in rows(&attention["runs"]) {
            let mut line = format!(
                "- {} `{}` {}: 待ち {}",
                text(&run["task_id"]),
                text(&run["run_id"]),
                text(&run["status"]),
                lasting(&run["wait_secs"])
            );
            if run["open"] == true {
                line.push_str("（継続中）");
            }
            if let Some(category) = run["category"].as_str() {
                line.push_str(&format!("。現在: {}", category_label(category)));
            } else if run["released"] == true {
                line.push_str("。タスクは解除済み");
            }
            self.line(&line);
            self.said(run, false);
        }
        self.heading(3, "現在の対応待ち");
        self.holding(
            rows(&attention["current"]["runs"])
                .iter()
                .filter(|run| run["category"] != "released"),
        );
    }

    fn failures(&mut self, failures: &Value) {
        let counts: Vec<String> = failures["by_status"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(status, runs)| format!("{status} {} 件", count(runs)))
            .collect();
        if !counts.is_empty() {
            self.line(&format!("- 件数: {}", counts.join("、")));
        }
        self.heading(3, "失敗した run");
        self.failed(rows(&failures["runs"]).iter());
        self.heading(3, "実行されなかった予定");
        self.skipped(rows(&failures["skipped"]));
    }

    /// The week next to the one before it, and the tasks that rose.
    fn compared(&mut self, report: &Value) {
        let previous = &report["previous"];
        if previous.is_null() {
            self.none();
            return;
        }
        self.line(&format!(
            "- 前の期間: {} 〜 {}",
            self.at(&previous["since"]),
            self.at(&previous["until"])
        ));
        let (then, now) = (&previous["overall"], &report["overall"]);
        let counted = |name: &str, key: &str| {
            vec![
                name.to_owned(),
                count(&then[key]).to_string(),
                count(&now[key]).to_string(),
            ]
        };
        let table = vec![
            counted("予定", "runs"),
            counted("omp 起動", "agent_started"),
            counted("変更なしで終えた omp 起動", "no_change_runs"),
            counted("人の対応待ちになった run", "attention"),
            vec![
                "待ち時間".to_owned(),
                lasting(&then["wait_secs"]),
                lasting(&now["wait_secs"]),
            ],
            vec![
                "費用".to_owned(),
                cost(&then["cost_usd"], then["cost_partial"] == true),
                cost(&now["cost_usd"], now["cost_partial"] == true),
            ],
        ];
        self.table(&["項目", "前の期間", "今回"], 1, &table);

        let increased: Vec<Vec<String>> = rows(&report["increased"])
            .iter()
            .map(|task| {
                let partial = task["cost_partial"] == true;
                vec![
                    cell(text(&task["task_id"])),
                    format!(
                        "{} → {}",
                        count(&task["previous_runs"]),
                        count(&task["runs"])
                    ),
                    format!(
                        "{} → {}",
                        cost(&task["previous_cost_usd"], partial),
                        cost(&task["cost_usd"], partial)
                    ),
                    format!(
                        "{} → {}",
                        count(&task["previous_no_change_runs"]),
                        count(&task["no_change_runs"])
                    ),
                ]
            })
            .collect();
        self.heading(3, "費用か変更なしの omp 起動が増えたタスク");
        if increased.is_empty() {
            self.none();
        } else {
            self.table(
                &["タスク", "予定", "費用", "変更なしの omp 起動"],
                1,
                &increased,
            );
        }
    }

    /// The coming week's load, or why it is not known.
    fn forecast(&mut self, forecast: &Value) {
        if let Some(error) = forecast["error"].as_str() {
            self.line(&format!("- 予測できません: {error}"));
            return;
        }
        let total = &forecast["total"];
        self.line(&format!(
            "- 期間: {} 〜 {}",
            self.at(&forecast["from"]),
            self.at(&forecast["until"])
        ));
        self.line(&format!(
            "- 予定 {} 件、予想される omp の起動 {} 回、予想される稼働 {}、同時実行の上限 {}",
            count(&total["count"]),
            figure(&total["expected_launches"]),
            lasting(&total["expected_secs"]),
            count(&forecast["max_concurrent"])
        ));
        let capacity = &forecast["capacity"];
        if capacity.is_object() {
            self.line(&format!(
                "- 追加確認 {} 件、実行枠やリソースの空き待ち {}、期間外に持ち越す稼働 {}",
                count(&forecast["follow_ups"]["count"]),
                lasting(&capacity["waits"]["expected_secs"]),
                lasting(&capacity["beyond"]["busy_secs"]),
            ));
        }
        let unestimated = count(&total["unestimated"]);
        if unestimated > 0 {
            let tasks: Vec<&str> = rows(&forecast["unestimated_tasks"])
                .iter()
                .filter_map(|task| task["task_id"].as_str())
                .collect();
            self.line(&format!(
                "- 実績がなく推定できない予定: {unestimated} 件（{}）。上の値は推定できた分だけです",
                tasks.join("、")
            ));
        }
        let unknown = count(&forecast["unknown_hours"]);
        if unknown > 0 {
            self.line(&format!("- 負荷を推定できない時間帯: {unknown} 枠"));
        }
        for error in rows(&forecast["errors"]) {
            self.line(&format!(
                "- 予定を読めないタスク: {}（{}）",
                text(&error["task"]),
                text(&error["error"])
            ));
        }
        if let Some(error) = forecast["load_error"].as_str() {
            self.line(&format!("- 実績を読めません: {error}"));
        }
        let busiest: Vec<Vec<String>> = rows(&forecast["busiest"])
            .iter()
            .map(|hour| {
                vec![
                    self.at(&hour["start"]),
                    count(&hour["count"]).to_string(),
                    count(&hour["follow_ups"]).to_string(),
                    lasting(&hour["forecast"]["slots"]["busy_secs"]),
                    percent(&hour["forecast"]["slots"]["use"]),
                    lasting(&hour["forecast"]["waiting_secs"]),
                    tally(&hour["unestimated"]),
                ]
            })
            .collect();
        if busiest.is_empty() {
            self.line("- 混雑が見込まれる時間帯: なし");
        } else {
            self.heading(3, "枠の使用率が高い時間帯");
            self.table(
                &[
                    "開始",
                    "予定",
                    "追加確認",
                    "予想稼働",
                    "枠の使用率",
                    "空き待ち",
                    "未推定",
                ],
                1,
                &busiest,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A page on the clock of Tokyo.
    fn page(report: &Value) -> String {
        let tokyo = FixedOffset::east_opt(9 * 3600).unwrap();
        render(report, &|at| at.with_timezone(&tokyo))
    }

    fn daily() -> Value {
        json!({
            "period": "daily",
            "basis": "first_result_at",
            "generated_at": "2026-12-13T01:05:00Z",
            "since": "2026-12-12T01:00:00Z",
            "until": "2026-12-13T01:00:00Z",
            "statuses": ["success", "no_changes"],
            "overall": {
                "runs": 5,
                "agent_started": 1,
                "by_status": {"success": 1, "no_changes": 4},
            },
            "tasks": {
                "deps|ui": {
                    "runs": 2,
                    "agent_started": 1,
                    "by_status": {"success": 1, "no_changes": 1},
                },
                "idle": {"runs": 3, "agent_started": 0, "by_status": {"no_changes": 3}},
            },
            "reasons": {"no_changes": {"preflight_empty": 4}},
            "results": [],
            "skipped": [],
            "resumed": [],
            "artifacts": [],
            "attention": {"needs_action": 0, "counts": {}, "runs": []},
            "active": {"count": 0, "tasks": [], "runs": []},
            "cost": {
                "cost_usd": null,
                "partial": true,
                "requests": 0,
                "unpriced_requests": 0,
                "sessions": 1,
                "sessions_read": 0,
                "sessions_missing": 1,
                "sessions_unreadable": 0,
                "tasks": {},
            },
        })
    }

    #[test]
    fn a_page_shows_the_local_clock_and_says_what_is_empty_or_unknown() {
        let page = page(&daily());
        assert!(
            page.contains(
                "- 対象期間: 2026-12-12 10:00 〜 2026-12-13 10:00（UTC+09:00、最初の結果が出た時刻で集計）"
            ),
            "{page}"
        );
        // A task name cannot break the table, and a zero is left blank.
        assert!(page.contains("| deps\\|ui | 2 | 1 | 1 | 1 |"), "{page}");
        assert!(page.contains("| 合計 | 5 | 1 | 1 | 4 |"), "{page}");
        // A task that only ever had nothing to do is counted below it.
        assert!(!page.contains("| idle |"), "{page}");
        assert!(
            page.contains("no_changes だけだったタスク: 1 件、合計 3 回"),
            "{page}"
        );
        assert!(
            page.contains("- no_changes: preflight: 対象なし 4 件"),
            "{page}"
        );
        // Nothing to list is said, and a cost nobody could read is not $0.
        assert!(
            page.contains("### 対応待ちの run（現在）\n\nなし\n"),
            "{page}"
        );
        assert!(page.contains("- 期間内の応答の合計: 不明"), "{page}");
        assert!(page.contains("- 会話記録がない run: 1 件"), "{page}");
        assert!(!page.contains("$0.00"), "{page}");
    }

    #[test]
    fn a_run_that_holds_its_task_is_shown_with_its_wait_its_first_line_and_its_commands() {
        let mut report = daily();
        report["attention"]["runs"] = json!([
            {
                "run_id": "01RUN",
                "task_id": "review",
                "status": "attention",
                "category": "needs_reply",
                "blocks_task": true,
                "available_actions": ["resume", "clear"],
                "summary": "\nWhich version?\nA long explanation follows.",
                "artifacts": ["https://github.com/acme/app/pull/12"],
                "since": "2026-12-12T22:00:00Z",
                "waiting_secs": 11_100.0,
            },
            {
                "run_id": "01PR",
                "task_id": "deps",
                "status": "attention",
                "category": "waiting_for_merge",
                "blocks_task": true,
                "available_actions": [],
                "summary": "Opened a pull request",
                "artifacts": [],
                "since": null,
                "waiting_secs": null,
            },
        ]);
        let page = page(&report);
        let (needs, done) = page.split_once("## できたもの").unwrap();

        assert!(
            needs.contains(
                "- review `01RUN` 返信待ち（attention）。2026-12-13 07:00 から 3 時間 5 分 待ち。\
                 次の実行を止めています。操作: `reveil resume 01RUN`、`reveil clear 01RUN`"
            ),
            "{page}"
        );
        assert!(needs.contains("  - Which version?\n"), "{page}");
        assert!(!page.contains("A long explanation"), "{page}");
        assert!(
            needs.contains("  - https://github.com/acme/app/pull/12"),
            "{page}"
        );
        // A run that only waits for its merge asks nothing of a human.
        assert!(!needs.contains("01PR"), "{page}");
        assert!(
            done.contains("- deps `01PR` マージ待ち（attention）"),
            "{page}"
        );
    }

    #[test]
    fn a_weekly_page_marks_a_lower_bound_and_says_why_there_is_no_forecast() {
        let report = json!({
            "period": "weekly",
            "generated_at": "2026-12-13T01:05:00Z",
            "since": "2026-12-06T01:00:00Z",
            "until": "2026-12-13T01:00:00Z",
            "statuses": ["no_changes", "skipped"],
            "overall": {
                "runs": 3,
                "agent_started": 1,
                "by_status": {"no_changes": 1, "skipped": 2},
                "cost_usd": 1.5,
                "cost_partial": true,
                "no_change_runs": 1,
                "attention": 0,
                "wait_secs": 0.0,
            },
            "tasks": {},
            "reasons": {"skipped": {"budget_exceeded": 1, "start_deadline_exceeded": 1}},
            "cost": {
                "cost_usd": 1.5,
                "partial": true,
                "requests": 4,
                "unpriced_requests": 1,
                "sessions": 2,
                "sessions_read": 1,
                "sessions_missing": 0,
                "sessions_unreadable": 1,
                "per_session_usd": 1.5,
                "roles": {"main": {"cost_usd": 1.5, "share": 1.0, "requests": 4}},
                "models": [{
                    "role": "main",
                    "model": "anthropic/main",
                    "cost_usd": 1.5,
                    "share": 1.0,
                    "requests": 4,
                }],
                "tasks": [],
                "top_runs": [],
            },
            "no_change_waste": {"runs": 0, "cost_usd": 0.0, "partial": false, "tasks": []},
            "attention": {
                "asked": 0,
                "open": 0,
                "wait_secs": 0.0,
                "runs": [],
                "current": {"needs_action": 0, "counts": {}, "runs": []},
            },
            "failures": {"by_status": {"skipped": 2}, "runs": [], "skipped": []},
            "previous": null,
            "increased": [],
            "forecast": {"error": "cannot load config"},
        });
        let page = page(&report);

        assert!(page.starts_with("# reveil 週次レポート\n"), "{page}");
        assert!(
            page.contains("- 合計: $1.50 以上（会話記録 2 件のうち 1 件を読み取り、応答 4 件）"),
            "{page}"
        );
        assert!(page.contains("- 読めなかった会話記録: 1 件"), "{page}");
        assert!(page.contains("- 価格のない応答: 1 件"), "{page}");
        assert!(page.contains("- 役割別: 本体 $1.50（100%）"), "{page}");
        assert!(
            page.contains("| 本体 | anthropic/main | 4 | $1.50 | 100% |"),
            "{page}"
        );
        assert!(page.contains("予算の上限を超過 1 件"), "{page}");
        assert!(page.contains("開始期限を超過 1 件"), "{page}");
        assert!(
            page.contains("## preflight の取りこぼし\n\nなし\n"),
            "{page}"
        );
        assert!(page.contains("## 前の期間との比較\n\nなし\n"), "{page}");
        assert!(
            page.contains("- 予測できません: cannot load config"),
            "{page}"
        );
    }
}
