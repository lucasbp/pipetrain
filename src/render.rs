use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write;
use std::time::Duration;

use crate::config::GateKind;
use crate::conflicts::Conflict;
use crate::elapsed;
use crate::model::Question;
use crate::plan::{Plan, SkippedOut, Stats};
use crate::planner::{Item, Rule, is_late_rule};
use crate::stage_view;
use crate::style::{bold, dim, green, paint, red, yellow};

mod compact;
pub use compact::compact;

fn api_summary(stats: &Stats) -> String {
    let left = stats
        .rate_remaining
        .map(|n| n.to_string())
        .unwrap_or_else(|| "?".to_string());
    let mut text = format!(
        "{} requests (core {}, graphql {}, search {})",
        stats.requests, stats.core_requests, stats.graphql_requests, stats.search_requests
    );
    if stats.cache_hits > 0 {
        text.push_str(&format!(", {} from cache", stats.cache_hits));
    }
    if stats.not_modified > 0 {
        text.push_str(&format!(", {} not modified", stats.not_modified));
    }
    text.push_str(&format!(", {left} left"));
    text
}

fn heading(color: &str, title: &str, note: &str) -> String {
    format!("{}  {}", paint(&format!("1;{color}"), title), dim(note))
}

fn conflict_files(files: &[String]) -> String {
    let shown = files
        .iter()
        .take(3)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    match files.len().saturating_sub(3) {
        0 => shown,
        extra => format!("{shown}, +{extra} more"),
    }
}

fn layer_paint(layer: &str, text: &str) -> String {
    let code = match layer {
        "lib" => "35",
        "client" => "34",
        "api" => "32",
        "bff" => "33",
        "front" => "36",
        _ => "2",
    };
    paint(code, text)
}

fn scope_code(scope: &str) -> &'static str {
    match scope {
        "train" => "32",
        "into-train" => "34",
        "shared-branch" => "35",
        "released" => "36",
        "author" => "33",
        "stack-parent" => "34",
        _ => "37",
    }
}

fn scope_label(scope: &str) -> &str {
    match scope {
        "shared-branch" => "shared",
        "stack-parent" => "stack parent",
        other => other,
    }
}

fn scope_paint(scope: &str, text: &str) -> String {
    paint(scope_code(scope), text)
}

fn pad(text: &str, width: usize) -> String {
    let len = text.chars().count();
    format!("{text}{}", " ".repeat(width.saturating_sub(len)))
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let cut: String = text.chars().take(max.saturating_sub(1)).collect();
    format!("{cut}…")
}

struct Names {
    prefix: Option<String>,
}

impl Names {
    fn new(plan: &Plan) -> Self {
        let prefix = match plan.orgs.as_slice() {
            [only] => Some(format!("{}/", only.to_lowercase())),
            _ => None,
        };
        Self { prefix }
    }

    fn short(&self, id: &str) -> String {
        match &self.prefix {
            Some(prefix) if id.to_lowercase().starts_with(prefix) => id[prefix.len()..].to_string(),
            _ => id.to_string(),
        }
    }
}

fn criterion(scope: &str, deploy_branch: &str) -> String {
    match scope {
        "train" => format!("head is {deploy_branch}"),
        "into-train" => format!("PR targets {deploy_branch}"),
        "shared-branch" => "same head branch in 2 or more repos".to_string(),
        "released" => "approved PR on any branch (--all)".to_string(),
        "author" => "open PR by a chosen author (--author, --mine)".to_string(),
        "stack-parent" => "head branch is the base of a selected PR".to_string(),
        "explicit" => "named on the command line".to_string(),
        other => other.to_string(),
    }
}

fn handle(author: &str) -> String {
    if author.is_empty() {
        String::new()
    } else {
        dim(&format!(" @{author}"))
    }
}

fn handle_width(author: &str) -> usize {
    if author.is_empty() {
        0
    } else {
        author.chars().count() + 2
    }
}

fn id_cell(id: &str, author: &str, width: usize) -> String {
    if author.is_empty() {
        return bold(&pad(id, width));
    }
    let used = id.chars().count() + handle_width(author);
    format!(
        "{}{}{}",
        bold(id),
        handle(author),
        " ".repeat(width.saturating_sub(used))
    )
}

struct Widths {
    id: usize,
    layer: usize,
    scope: usize,
}

fn widths(plan: &Plan, names: &Names) -> Widths {
    Widths {
        id: plan
            .items
            .iter()
            .filter(|i| !i.hidden)
            .map(|i| names.short(&i.id).chars().count() + handle_width(&i.author))
            .max()
            .unwrap_or(0),
        layer: plan
            .items
            .iter()
            .filter(|i| !i.hidden)
            .filter_map(|i| i.layer.as_deref())
            .map(|l| l.chars().count() + 2)
            .max()
            .unwrap_or(0),
        scope: plan
            .items
            .iter()
            .filter(|i| !i.hidden)
            .map(|i| scope_label(&i.scope).chars().count())
            .max()
            .unwrap_or(0),
    }
}

fn item_line(out: &mut String, item: &Item, names: &Names, w: &Widths, marked: bool, stage: bool) {
    let mark = if marked { red("?") } else { " ".to_string() };
    let step = if stage {
        dim(&format!("s{} ", item.stage))
    } else {
        String::new()
    };
    let layer_text = item
        .layer
        .as_deref()
        .map(|l| format!("[{l}]"))
        .unwrap_or_default();
    let layer = match item.layer.as_deref() {
        Some(l) => layer_paint(l, &pad(&layer_text, w.layer)),
        None => " ".repeat(w.layer),
    };
    let scope = scope_paint(&item.scope, &pad(scope_label(&item.scope), w.scope));
    let _ = writeln!(
        out,
        "  {step}{mark} {}  {layer} {scope}  {}",
        id_cell(&names.short(&item.id), &item.author, w.id),
        clip(&item.title, 52)
    );
}

fn after_lines(out: &mut String, item: &Item, names: &Names, indent: &str) {
    for dep in item
        .after
        .iter()
        .filter(|d| !d.implied && d.rule != Rule::Gate)
    {
        let _ = writeln!(
            out,
            "{indent}{} {}  {}",
            dim("after"),
            bold(&names.short(&dep.id)),
            dim(&format!("({}: {})", dep.rule.as_str(), dep.reason))
        );
    }
}

fn feed_checks(out: &mut String, plan: &Plan) {
    let mut checks = BTreeSet::new();
    for item in plan.items.iter().filter(|item| !item.hidden) {
        for dep in &item.after {
            if let (Some(package), Some(version)) = (&dep.package, &dep.version)
                && (dep.published.is_some() || dep.feed_error.is_some())
            {
                let registry = dep.feed_coordinate.as_ref().map(|c| c.ecosystem.as_str());
                checks.insert((
                    registry,
                    package,
                    version,
                    dep.published,
                    dep.feed_error.as_deref(),
                ));
            }
        }
    }
    for (registry, package, version, published, error) in checks {
        let prefix = registry.map(|r| format!("{r}:")).unwrap_or_default();
        let _ = writeln!(
            out,
            "  feed  {prefix}{package} {version}{}",
            crate::emit::feed_suffix(published, error)
        );
    }
}

fn origin_section(out: &mut String, plan: &Plan, names: &Names) {
    let scopes = [
        "train",
        "into-train",
        "shared-branch",
        "released",
        "author",
        "stack-parent",
        "explicit",
    ];
    let present: Vec<&str> = scopes
        .into_iter()
        .filter(|s| {
            plan.items.iter().any(|i| !i.hidden && i.scope == *s)
                || plan.skipped.iter().any(|k| !k.hidden && k.scope == *s)
        })
        .collect();
    if present.is_empty() {
        return;
    }
    let _ = writeln!(
        out,
        "\n{}",
        heading("36", "WHERE IT CAME FROM", "how each PR got into the queue")
    );
    let label_width = present
        .iter()
        .map(|s| scope_label(s).chars().count())
        .max()
        .unwrap_or(6)
        .max(6);
    for scope in present {
        let ready: Vec<&Item> = plan
            .items
            .iter()
            .filter(|i| !i.hidden && i.scope == scope)
            .collect();
        let skipped = plan
            .skipped
            .iter()
            .filter(|s| !s.hidden && s.scope == scope)
            .count();
        let counts = if skipped > 0 {
            format!(
                "{} ready, {}",
                ready.len(),
                yellow(&format!("{skipped} skipped"))
            )
        } else {
            format!("{} ready", ready.len())
        };
        let _ = writeln!(
            out,
            "  {} {}  {}  {}",
            scope_paint(scope, "●"),
            scope_paint(scope, &pad(scope_label(scope), label_width)),
            counts,
            dim(&criterion(scope, &plan.deploy_branch))
        );
        if scope == "shared-branch" {
            let mut by_branch: BTreeMap<&str, Vec<String>> = BTreeMap::new();
            for item in &ready {
                by_branch
                    .entry(item.head.as_str())
                    .or_default()
                    .push(names.short(&item.id));
            }
            for (branch, ids) in by_branch {
                let _ = writeln!(
                    out,
                    "        {}  {}",
                    bold(branch),
                    ids.join(dim(" · ").as_str())
                );
            }
        }
    }
}

fn order_section(out: &mut String, plan: &Plan, names: &Names, by_id: &HashMap<&str, &Item>) {
    if plan.items.iter().all(|i| i.hidden) {
        return;
    }
    let _ = writeln!(
        out,
        "\n{}",
        heading(
            "36",
            "ORDER",
            "a step starts when every PR of the step above is merged and deployed"
        )
    );
    let sep = dim(" · ");
    let kind_of = |item: &Item| match item.gate {
        Some(GateKind::Ddl) => "DDL",
        Some(GateKind::Infra) => "infra",
        None => "",
    };
    let early: Vec<String> = plan
        .gate
        .iter()
        .filter_map(|id| by_id.get(id.as_str()))
        .filter(|item| !item.gate_late)
        .map(|item| format!("{} {}", bold(&names.short(&item.id)), yellow(kind_of(item))))
        .collect();
    if !early.is_empty() {
        let _ = writeln!(
            out,
            "  {} {}  {}",
            red("pause"),
            early.join(&sep),
            dim("(you confirm first)")
        );
    }
    let mut stages: BTreeMap<usize, Vec<&Item>> = BTreeMap::new();
    for item in plan
        .items
        .iter()
        .filter(|i| !i.hidden && (!i.manual_pause || i.gate_late))
    {
        stages.entry(item.stage).or_default().push(item);
    }
    for (stage, items) in stages {
        let cells: Vec<String> = items
            .iter()
            .map(|i| {
                let id = names.short(&i.id);
                if i.gate_late {
                    return format!("{} {} {}", bold(&id), yellow(kind_of(i)), red("(pause)"));
                }
                match i.layer.as_deref() {
                    Some(l) => layer_paint(l, &id),
                    None => id,
                }
            })
            .collect();
        let _ = writeln!(
            out,
            "  {} {}  {}",
            dim("step"),
            bold(&format!("{stage}")),
            cells.join(&sep)
        );
    }
}

pub fn text(plan: &Plan) -> String {
    let mut out = String::new();
    let names = Names::new(plan);
    let w = widths(plan, &names);
    let by_id: HashMap<&str, &Item> = plan
        .items
        .iter()
        .filter(|i| !i.hidden)
        .map(|i| (i.id.as_str(), i))
        .collect();
    let visible_questions: Vec<&Question> = plan.questions.iter().filter(|q| !q.hidden).collect();
    let visible_skipped: Vec<&SkippedOut> = plan.skipped.iter().filter(|s| !s.hidden).collect();
    let ready_count = by_id.len();
    let marked: HashMap<&str, usize> = visible_questions
        .iter()
        .filter_map(|q| q.pr.as_deref())
        .fold(HashMap::new(), |mut acc, id| {
            *acc.entry(id).or_default() += 1;
            acc
        });

    let _ = writeln!(
        out,
        "{}  {}",
        bold("pipetrain plan"),
        dim("(read-only, nothing was merged)")
    );
    let _ = writeln!(out, "  {} {}", dim("train    "), plan.train);
    if let Some(info) = &plan.profile {
        let _ = writeln!(
            out,
            "  {} {} ({})",
            dim("profile  "),
            info.name,
            info.source.label()
        );
    }
    let _ = writeln!(out, "  {} {}", dim("orgs     "), plan.orgs.join(", "));
    let skipped = if visible_skipped.is_empty() {
        format!("{} skipped", visible_skipped.len())
    } else {
        yellow(&format!("{} skipped", visible_skipped.len()))
    };
    let questions = if visible_questions.is_empty() {
        format!("{} questions", visible_questions.len())
    } else {
        red(&format!("{} questions", visible_questions.len()))
    };
    let _ = writeln!(
        out,
        "  {} {}, {}, {}",
        dim("found    "),
        green(&format!("{ready_count} ready")),
        skipped,
        questions
    );
    let _ = writeln!(
        out,
        "  {} peak {} at once (cap {})",
        dim("parallel "),
        plan.stats.peak_parallel,
        plan.stats.max_parallel
    );
    if plan.stats.effective_parallel != plan.stats.peak_parallel {
        let _ = writeln!(
            out,
            "  {} {} at once after the serial rules below",
            dim("effective "),
            plan.stats.effective_parallel
        );
    }
    for line in stage_view::lines(&plan.stages, &|id| names.short(id)) {
        let _ = writeln!(out, "  {} {}", dim("stages   "), line);
    }
    let saved = if plan.stats.deploys_saved > 0 {
        green(&format!("{} after bundling", plan.stats.deploys_after))
    } else {
        format!("{} after bundling", plan.stats.deploys_after)
    };
    let _ = writeln!(
        out,
        "  {} {} now, {}",
        dim("deploys  "),
        plan.stats.deploys_now,
        saved
    );
    let _ = writeln!(
        out,
        "  {} {}",
        dim("api      "),
        dim(&api_summary(&plan.stats))
    );
    let _ = writeln!(
        out,
        "  {} {}",
        dim("time     "),
        dim(&elapsed::format(Duration::from_millis(
            plan.stats.elapsed_ms
        )))
    );
    if plan.stats.hidden_by_author > 0 {
        let noun = if plan.stats.hidden_by_author == 1 {
            "PR"
        } else {
            "PRs"
        };
        let _ = writeln!(
            out,
            "  {} {}",
            dim("hidden   "),
            dim(&format!("{} {noun} by others", plan.stats.hidden_by_author))
        );
    }

    if plan.items.is_empty() {
        let _ = writeln!(out, "\n{}", yellow("Nothing ready to plan."));
        if plan.train != "explicit PRs" && plan.train != "all released PRs" {
            let _ = writeln!(
                out,
                "Tip: nothing is on {} today. Run with --all to plan every approved PR across the orgs.",
                plan.train
            );
        }
    }

    origin_section(&mut out, plan, &names);
    order_section(&mut out, plan, &names, &by_id);

    if plan.gate.iter().any(|id| by_id.contains_key(id.as_str())) {
        let all_late = plan
            .gate
            .iter()
            .filter_map(|id| by_id.get(id.as_str()))
            .all(|item| item.gate_late);
        let note = if all_late {
            "runs after the PRs it waits for, pauses for your confirmation first"
        } else {
            "runs first, pauses for your confirmation"
        };
        let _ = writeln!(out, "\n{}", heading("31", "GATE", note));
        for id in &plan.gate {
            if let Some(item) = by_id.get(id.as_str()) {
                item_line(
                    &mut out,
                    item,
                    &names,
                    &w,
                    marked.contains_key(id.as_str()),
                    false,
                );
                let kind = match item.gate {
                    Some(GateKind::Ddl) => "DDL",
                    Some(GateKind::Infra) => "infra",
                    None => "",
                };
                let reason = item.gate_reason.as_deref().unwrap_or("");
                let note = if item.gate_late {
                    let waits: BTreeSet<&str> = item
                        .after
                        .iter()
                        .filter(|d| is_late_rule(d.rule))
                        .map(|d| d.id.as_str())
                        .collect();
                    let shown: Vec<String> = waits.into_iter().map(|id| names.short(id)).collect();
                    format!(
                        "runs after {}, pauses for your confirmation first",
                        shown.join(", ")
                    )
                } else {
                    "every lane below waits for this".to_string()
                };
                let _ = writeln!(
                    out,
                    "        {} {}  {}",
                    yellow(kind),
                    dim(&format!("({reason})")),
                    dim(&note)
                );
                after_lines(&mut out, item, &names, "        ");
            }
        }
    }

    for (n, lane) in plan.lanes.iter().enumerate() {
        if !lane.iter().any(|id| by_id.contains_key(id.as_str())) {
            continue;
        }
        let _ = writeln!(out, "\n{}", paint("1;36", &format!("LANE {}", n + 1)));
        for id in lane {
            if let Some(item) = by_id.get(id.as_str()) {
                item_line(
                    &mut out,
                    item,
                    &names,
                    &w,
                    marked.contains_key(id.as_str()),
                    true,
                );
                after_lines(&mut out, item, &names, "            ");
            }
        }
    }

    if !plan.packs.is_empty() {
        let _ = writeln!(
            out,
            "\n{}",
            heading(
                "32",
                "BUNDLE",
                "default for PRs of the same repo: merge them locally, test once, 1 CI, 1 merge"
            )
        );
        for line in crate::pack::lines(plan) {
            let _ = writeln!(out, "  {line}");
        }
    }

    let retargets: Vec<_> = plan
        .bundles
        .iter()
        .filter(|b| !crate::pack::covers(plan, &b.repo, &b.base))
        .collect();
    if !retargets.is_empty() {
        let _ = writeln!(
            out,
            "\n{}",
            heading(
                "32",
                "BUNDLES",
                "one deploy branch instead of N deploys (suggestion, nothing was changed)"
            )
        );
        for b in retargets {
            let ids = b
                .retarget
                .iter()
                .map(|id| names.short(id))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = writeln!(
                out,
                "  {}  {} PRs into {} -> 1 deploy, {}",
                bold(&names.short(&b.repo)),
                b.deploys_now,
                b.base,
                green(&format!("saves {}", b.saved))
            );
            match &b.existing_train_pr {
                None => {
                    let _ = writeln!(
                        out,
                        "        {}",
                        dim(&format!(
                            "create {} from {}, retarget {ids}, merge them there, then open one PR {} -> {}",
                            b.branch, b.base, b.branch, b.base
                        ))
                    );
                }
                Some(existing) => {
                    let _ = writeln!(
                        out,
                        "        {}",
                        dim(&format!(
                            "retarget {ids} to {} and merge them there; {} then carries all of them",
                            b.branch,
                            names.short(existing)
                        ))
                    );
                }
            }
        }
    }

    let conflicts: Vec<&Conflict> = plan
        .conflicts
        .iter()
        .filter(|c| !plan.is_hidden(&c.a) || !plan.is_hidden(&c.b))
        .collect();
    if !conflicts.is_empty() {
        let _ = writeln!(
            out,
            "\n{}",
            heading(
                "35",
                "CONFLICTS",
                "same repo, same files; the order does not change"
            )
        );
        for c in conflicts {
            let _ = writeln!(
                out,
                "  {} and {}  {} ({})",
                bold(&names.short(&c.a)),
                bold(&names.short(&c.b)),
                c.file_count(),
                c.kind
            );
            let _ = writeln!(out, "        {}", dim(&conflict_files(&c.files)));
        }
    }

    if !visible_skipped.is_empty() {
        let _ = writeln!(
            out,
            "\n{}",
            heading("33", "SKIPPED", "not ready, left out of the plan")
        );
        for s in visible_skipped {
            let _ = writeln!(
                out,
                "  {}{}  {}  {}  {}",
                bold(&names.short(&s.id)),
                handle(&s.author),
                dim(&clip(&s.title, 40)),
                scope_paint(
                    &s.scope,
                    &format!("[{}: {}]", scope_label(&s.scope), clip(&s.head, 32))
                ),
                yellow(&format!("({})", s.reasons.join(", ")))
            );
        }
    }

    feed_checks(&mut out, plan);
    let preflight = plan.preflight_lines();
    if !preflight.is_empty() {
        let _ = writeln!(out, "\n{}", bold("PREFLIGHT"));
        for mut line in preflight {
            for pr in &plan.preflight {
                line = line.replace(&pr.id, &names.short(&pr.id));
            }
            let _ = writeln!(out, "  {line}");
        }
    }

    if !visible_questions.is_empty() {
        let _ = writeln!(
            out,
            "\n{}",
            heading("31", "?  QUESTIONS", "the planner could not decide these")
        );
        for q in visible_questions {
            let who = q.pr.as_deref().map(|id| names.short(id));
            let _ = writeln!(
                out,
                "  {}  {}  {}",
                bold(who.as_deref().unwrap_or("-")),
                red(&format!("[{}]", q.code)),
                q.message
            );
            let _ = writeln!(out, "        {} {}", dim("fix:"), q.hint);
        }
    }

    if !plan.notes.is_empty() {
        let _ = writeln!(out, "\n{}", bold("NOTES"));
        for note in &plan.notes {
            let _ = writeln!(out, "  {}", dim(note));
        }
    }
    out
}
