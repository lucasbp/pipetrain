use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::bundle::{base_suffix, is_stacked};
use crate::config::MergeConfig;
use crate::plan::{Plan, SkippedOut};
use crate::planner::Item;

pub const DIVERTED: &str = "goes in the bundle of its repo";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Pack {
    pub repo: String,
    pub base: String,
    pub branch: String,
    pub ids: Vec<String>,
    pub saved: usize,
}

pub fn branch_name(deploy_branch: &str, train_prefix: &str, base: &str) -> String {
    let date = deploy_branch
        .get(train_prefix.len()..)
        .filter(|_| {
            deploy_branch
                .to_lowercase()
                .starts_with(&train_prefix.to_lowercase())
        })
        .unwrap_or(deploy_branch)
        .trim_matches('/');
    let suffix = base_suffix(base);
    let suffix = if suffix.is_empty() { "base" } else { &suffix };
    format!("bundle/{date}-{suffix}")
}

fn order_key(item: &Item) -> (usize, usize, u64) {
    (
        item.stage,
        item.layer_rank.unwrap_or(usize::MAX),
        item.number,
    )
}

fn eligible(item: &Item, merge: &MergeConfig, train_prefix: &str) -> bool {
    !item.hidden
        && item.gate.is_none()
        && !item.manual_pause
        && !is_stacked(&item.base, train_prefix)
        && merge.bundles_repo(&format!("{}/{}", item.org, item.repo))
}

pub fn groups(
    items: &[Item],
    merge: &MergeConfig,
    deploy_branch: &str,
    train_prefix: &str,
) -> Vec<Pack> {
    let mut grouped: BTreeMap<(String, String), Vec<&Item>> = BTreeMap::new();
    for item in items.iter().filter(|i| eligible(i, merge, train_prefix)) {
        let slug = format!("{}/{}", item.org, item.repo).to_lowercase();
        grouped
            .entry((slug, item.base.clone()))
            .or_default()
            .push(item);
    }
    grouped
        .into_values()
        .filter_map(|mut members| {
            loop {
                let kept: Vec<&Item> = members
                    .iter()
                    .copied()
                    .filter(|member| independent(member, &members, items))
                    .collect();
                if kept.len() == members.len() {
                    break;
                }
                members = kept;
            }
            if members.len() < 2 {
                return None;
            }
            members.sort_by_key(|item| order_key(item));
            let first = members[0];
            Some(Pack {
                repo: format!("{}/{}", first.org, first.repo),
                base: first.base.clone(),
                branch: branch_name(deploy_branch, train_prefix, &first.base),
                ids: members.iter().map(|item| item.id.clone()).collect(),
                saved: members.len() - 1,
            })
        })
        .collect()
}

fn independent(member: &Item, group: &[&Item], items: &[Item]) -> bool {
    let inside: BTreeSet<&str> = group.iter().map(|item| item.id.as_str()).collect();
    let own_deps_inside = member
        .after
        .iter()
        .all(|dep| inside.contains(dep.id.as_str()));
    let nobody_outside_waits = items
        .iter()
        .filter(|other| !inside.contains(other.id.as_str()))
        .all(|other| other.after.iter().all(|dep| dep.id != member.id));
    own_deps_inside && nobody_outside_waits
}

pub fn divert(plan: &mut Plan) -> Vec<Pack> {
    let packs = plan.packs.clone();
    if packs.is_empty() {
        return packs;
    }
    let members: BTreeMap<String, &Pack> = packs
        .iter()
        .flat_map(|pack| pack.ids.iter().map(move |id| (id.clone(), pack)))
        .collect();
    let (kept, moved): (Vec<Item>, Vec<Item>) = std::mem::take(&mut plan.items)
        .into_iter()
        .partition(|item| !members.contains_key(&item.id));
    plan.items = kept;
    plan.gate.retain(|id| !members.contains_key(id));
    plan.preflight
        .retain(|readiness| !members.contains_key(&readiness.id));
    for lane in &mut plan.lanes {
        lane.retain(|id| !members.contains_key(id));
    }
    plan.lanes.retain(|lane| !lane.is_empty());
    for item in moved {
        let pack = members[&item.id];
        plan.skipped.push(SkippedOut {
            id: item.id.clone(),
            title: item.title.clone(),
            url: item.url.clone(),
            author: item.author.clone(),
            scope: item.scope.clone(),
            head: item.head.clone(),
            reasons: vec![format!(
                "{DIVERTED} ({} into {}, branch {}): run pipetrain bundle",
                pack.repo, pack.base, pack.branch
            )],
            blocked_by: Vec::new(),
            hidden: false,
        });
    }
    plan.skipped.sort_by(|a, b| a.id.cmp(&b.id));
    packs
}

pub fn command(plan: &Plan, pack: &Pack) -> String {
    let profile = plan
        .profile
        .as_ref()
        .map(|profile| format!(" --profile {}", profile.name))
        .unwrap_or_default();
    format!("pipetrain bundle{profile} {}", pack.ids.join(" "))
}

pub fn covers(plan: &Plan, repo: &str, base: &str) -> bool {
    plan.packs
        .iter()
        .any(|pack| pack.repo.eq_ignore_ascii_case(repo) && pack.base == base)
}

pub fn lines(plan: &Plan) -> Vec<String> {
    plan.packs
        .iter()
        .map(|pack| {
            format!(
                "{}: {} PRs into {} as one bundle ({}), 1 CI and 1 merge instead of {}; dry run: {}",
                pack.repo,
                pack.ids.len(),
                pack.base,
                pack.branch,
                pack.ids.len(),
                command(plan, pack)
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, GateKind, SameRepo};
    use crate::model::Readiness;
    use crate::planner::{Dependency, Rule};

    const DEPLOY: &str = "deploy/30-11-2026";

    fn item(repo: &str, number: u64) -> Item {
        Item {
            id: format!("acme/{repo}#{number}"),
            org: "acme".to_string(),
            repo: repo.to_string(),
            number,
            title: format!("change {number}"),
            url: format!("https://github.com/acme/{repo}/pull/{number}"),
            author: String::new(),
            head: format!("feat/{number}"),
            base: "master".to_string(),
            sha: String::new(),
            layer: None,
            layer_rank: None,
            scope: "explicit".to_string(),
            gate: None,
            gate_reason: None,
            manual_pause: false,
            gate_late: false,
            stage: 0,
            lane: None,
            after: Vec::new(),
            hidden: false,
        }
    }

    fn waits_for(id: &str) -> Dependency {
        Dependency {
            id: id.to_string(),
            rule: Rule::DependsOn,
            reason: "depends on".to_string(),
            implied: false,
            package: None,
            version: None,
            published: None,
            feed_error: None,
            feed_coordinate: None,
            feed_restriction: None,
        }
    }

    fn readiness(id: &str) -> Readiness {
        Readiness {
            id: id.to_string(),
            status: "ready".to_string(),
            causes: Vec::new(),
            next_step: String::new(),
            base: "master".to_string(),
            default_branch: "master".to_string(),
            merge_state_status: String::new(),
            warnings: Vec::new(),
            exceptions: Vec::new(),
            checks: Vec::new(),
        }
    }

    fn empty_plan() -> Plan {
        let cfg = Config::parse("orgs = [\"acme\"]").unwrap();
        let rules = crate::config::Rules::new(&cfg).unwrap();
        crate::plan::build(
            &rules,
            crate::plan::Gathered {
                generated_at: "2026-11-30T10:00:00-03:00".to_string(),
                train: DEPLOY.to_string(),
                deploy_branch: DEPLOY.to_string(),
                train_prefix: "deploy/".to_string(),
                orgs: cfg.orgs.clone(),
                ready: Vec::new(),
                skipped: Vec::new(),
                questions: Vec::new(),
                external: BTreeMap::new(),
                publishers: crate::publishers::Publishers::new(),
                references: Default::default(),
                max_parallel: cfg.max_parallel,
                requests: 0,
                rate_remaining: None,
            },
        )
    }

    fn pack_of(items: &[Item]) -> Vec<Pack> {
        groups(items, &MergeConfig::default(), DEPLOY, "deploy/")
    }

    #[test]
    fn the_bundle_branch_keeps_the_train_date_and_the_base() {
        assert_eq!(
            branch_name("deploy/30-11-2026", "deploy/", "master"),
            "bundle/30-11-2026-master"
        );
        assert_eq!(
            branch_name("deploy/30-11-2026", "deploy", "feature/X"),
            "bundle/30-11-2026-feature-x"
        );
        assert_eq!(
            branch_name("train-30", "deploy/", "main"),
            "bundle/train-30-main"
        );
    }

    #[test]
    fn groups_joins_independent_prs_of_the_same_repo_and_base() {
        let items = vec![item("api", 2), item("api", 1), item("web", 3)];
        let packs = pack_of(&items);
        assert_eq!(packs.len(), 1);
        assert_eq!(packs[0].repo, "acme/api");
        assert_eq!(packs[0].base, "master");
        assert_eq!(packs[0].ids, vec!["acme/api#1", "acme/api#2"]);
        assert_eq!(packs[0].saved, 1);
        assert_eq!(packs[0].branch, "bundle/30-11-2026-master");
    }

    #[test]
    fn groups_ignores_a_single_pr() {
        assert!(pack_of(&[item("api", 1)]).is_empty());
    }

    #[test]
    fn groups_leaves_out_a_pr_with_a_gate() {
        let mut gated = item("api", 2);
        gated.gate = Some(GateKind::Ddl);
        assert!(pack_of(&[item("api", 1), gated.clone()]).is_empty());
        let packs = pack_of(&[item("api", 1), gated, item("api", 3)]);
        assert_eq!(packs[0].ids, vec!["acme/api#1", "acme/api#3"]);
    }

    #[test]
    fn groups_leaves_out_repos_listed_as_one_by_one() {
        let merge = MergeConfig {
            one_by_one_repos: vec!["acme/api".to_string()],
            ..MergeConfig::default()
        };
        let items = vec![
            item("api", 1),
            item("api", 2),
            item("web", 3),
            item("web", 4),
        ];
        let packs = groups(&items, &merge, DEPLOY, "deploy/");
        assert_eq!(packs.len(), 1);
        assert_eq!(packs[0].repo, "acme/web");
    }

    #[test]
    fn groups_is_empty_when_same_repo_is_one_by_one() {
        let merge = MergeConfig {
            same_repo: SameRepo::OneByOne,
            ..MergeConfig::default()
        };
        let items = vec![item("api", 1), item("api", 2)];
        assert!(groups(&items, &merge, DEPLOY, "deploy/").is_empty());
    }

    #[test]
    fn groups_drops_a_pr_another_repo_depends_on() {
        let mut web = item("web", 9);
        web.after = vec![waits_for("acme/api#2")];
        let items = vec![item("api", 1), item("api", 2), item("api", 3), web];
        let packs = pack_of(&items);
        assert_eq!(packs.len(), 1);
        assert_eq!(packs[0].ids, vec!["acme/api#1", "acme/api#3"]);
    }

    #[test]
    fn divert_moves_members_to_skipped_with_the_reason() {
        let mut plan = empty_plan();
        let api1 = item("api", 1);
        let api2 = item("api", 2);
        let web = item("web", 3);
        plan.items = vec![api1.clone(), api2.clone(), web.clone()];
        plan.gate = vec![api2.id.clone(), web.id.clone()];
        plan.preflight = vec![readiness(&api1.id), readiness(&api2.id), readiness(&web.id)];
        plan.lanes = vec![vec![api1.id.clone(), api2.id.clone()], vec![web.id.clone()]];
        plan.packs = pack_of(&plan.items);
        assert_eq!(plan.packs.len(), 1);

        let packs = divert(&mut plan);

        assert_eq!(packs.len(), 1);
        assert_eq!(
            plan.items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
            vec!["acme/web#3"]
        );
        assert_eq!(plan.gate, vec!["acme/web#3"]);
        assert_eq!(
            plan.preflight
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>(),
            vec!["acme/web#3"]
        );
        assert_eq!(plan.lanes, vec![vec!["acme/web#3".to_string()]]);
        let moved: Vec<&str> = plan
            .skipped
            .iter()
            .filter(|s| s.reasons[0].starts_with(DIVERTED))
            .map(|s| s.id.as_str())
            .collect();
        assert_eq!(moved, vec!["acme/api#1", "acme/api#2"]);
        assert!(plan.skipped[0].reasons[0].contains("bundle/30-11-2026-master"));
    }

    #[test]
    fn divert_without_packs_changes_nothing() {
        let mut plan = empty_plan();
        plan.items = vec![item("api", 1)];
        assert!(divert(&mut plan).is_empty());
        assert_eq!(plan.items.len(), 1);
        assert!(plan.skipped.is_empty());
    }
}
