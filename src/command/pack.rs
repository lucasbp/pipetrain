use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;

use super::apply::{Gate, gate};
use super::{PlanOptions, build_plan_with_config};
use crate::bundle::is_stacked;
use crate::config::Config;
use crate::github::{Client, PrWrite};
use crate::model::{Checks, PrKey, Review};
use crate::pack::Pack;
use crate::plan::Plan;

pub const EXIT_STOPPED: i32 = 5;
const CI_POLL: Duration = Duration::from_secs(20);
const CI_START_GRACE: Duration = Duration::from_secs(180);
const UNION_ATTRIBUTES: &str = "*.md merge=union\nCHANGELOG* merge=union\n";

pub struct PackOptions {
    pub plan: PlanOptions,
    pub apply: bool,
    pub yes: bool,
    pub test: Option<String>,
    pub no_test: bool,
    pub no_merge: bool,
    pub workdir: Option<PathBuf>,
    pub ci_timeout_minutes: u64,
    pub method: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Member {
    pub id: String,
    pub number: u64,
    pub title: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tolerated: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Planned,
    Done,
    Stopped,
    Failed,
}

#[derive(Debug, Serialize)]
pub struct Group {
    pub repo: String,
    pub base: String,
    pub branch: String,
    pub members: Vec<Member>,
    pub status: Status,
    pub steps: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_sha: Option<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub schema: u32,
    pub applied: bool,
    pub groups: Vec<Group>,
}

pub fn tolerable(reason: &str) -> bool {
    reason == "branch behind its base, update it"
        || reason == "checks pending"
        || reason.starts_with("merge conflict")
        || reason.starts_with("branch protection blocks merge")
        || reason.starts_with("conflicts with ")
}

fn group_for<'a>(groups: &'a mut [Group], repo: &str, base: &str) -> Option<&'a mut Group> {
    groups
        .iter_mut()
        .find(|g| g.repo.eq_ignore_ascii_case(repo) && g.base == base)
}

fn new_group(plan: &Plan, cfg: &Config, repo: &str, base: &str) -> Group {
    Group {
        repo: repo.to_string(),
        base: base.to_string(),
        branch: crate::pack::branch_name(&plan.deploy_branch, &cfg.train_prefix, base),
        members: Vec::new(),
        status: Status::Planned,
        steps: Vec::new(),
        pr: None,
        merge_sha: None,
        detail: String::new(),
    }
}

fn from_pack(plan: &Plan, pack: &Pack) -> Group {
    let members = pack
        .ids
        .iter()
        .filter_map(|id| plan.items.iter().find(|item| &item.id == id))
        .map(|item| Member {
            id: item.id.clone(),
            number: item.number,
            title: item.title.clone(),
            tolerated: Vec::new(),
        })
        .collect();
    Group {
        repo: pack.repo.clone(),
        base: pack.base.clone(),
        branch: pack.branch.clone(),
        members,
        status: Status::Planned,
        steps: Vec::new(),
        pr: None,
        merge_sha: None,
        detail: String::new(),
    }
}

fn lone_item_joins(plan: &Plan, cfg: &Config, group: &mut Group) {
    if !group.members.is_empty() {
        return;
    }
    let lone = plan.items.iter().find(|item| {
        format!("{}/{}", item.org, item.repo).eq_ignore_ascii_case(&group.repo)
            && item.base == group.base
            && !item.hidden
            && item.gate.is_none()
            && item.after.is_empty()
            && !plan
                .items
                .iter()
                .any(|other| other.after.iter().any(|dep| dep.id == item.id))
            && cfg.merge.bundles_repo(&group.repo)
    });
    if let Some(item) = lone {
        group.members.push(Member {
            id: item.id.clone(),
            number: item.number,
            title: item.title.clone(),
            tolerated: Vec::new(),
        });
    }
}

pub fn select(plan: &Plan, cfg: &Config, client: &mut Client) -> Result<Vec<Group>> {
    let mut groups: Vec<Group> = plan
        .packs
        .iter()
        .map(|pack| from_pack(plan, pack))
        .collect();
    for skipped in plan.skipped.iter().filter(|s| !s.hidden) {
        if skipped.reasons.is_empty() || !skipped.reasons.iter().all(|r| tolerable(r)) {
            continue;
        }
        let Some(key) = PrKey::parse(&skipped.id) else {
            continue;
        };
        let Some(pr) = client.pr(&key)? else {
            continue;
        };
        let slug = key.slug();
        if !cfg.merge.bundles_repo(&slug) || is_stacked(&pr.base_ref, &cfg.train_prefix) {
            continue;
        }
        let member = Member {
            id: skipped.id.clone(),
            number: key.number,
            title: pr.title.clone(),
            tolerated: skipped.reasons.clone(),
        };
        if let Some(group) = group_for(&mut groups, &slug, &pr.base_ref) {
            group.members.push(member);
            continue;
        }
        let mut group = new_group(plan, cfg, &slug, &pr.base_ref);
        lone_item_joins(plan, cfg, &mut group);
        group.members.push(member);
        groups.push(group);
    }
    groups.retain(|group| group.members.len() >= 2);
    Ok(groups)
}

fn workdir_for(opts: &PackOptions, repo: &str) -> Result<PathBuf> {
    if let Some(dir) = &opts.workdir {
        return Ok(dir.join(repo.replace('/', "-")));
    }
    let base = dirs::cache_dir().ok_or_else(|| anyhow!("no cache dir: pass --workdir"))?;
    Ok(base
        .join("pipetrain")
        .join("bundle")
        .join(repo.replace('/', "-")))
}

fn base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(TABLE[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

struct Git {
    dir: PathBuf,
    header: String,
}

impl Git {
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new("git");
        command
            .args(args)
            .current_dir(&self.dir)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "http.https://github.com/.extraheader")
            .env("GIT_CONFIG_VALUE_0", &self.header);
        command
    }

    fn output(&self, args: &[&str]) -> Result<Output> {
        self.command(args)
            .output()
            .with_context(|| format!("could not run git {}", args.join(" ")))
    }

    fn run(&self, args: &[&str]) -> Result<String> {
        let out = self.output(args)?;
        if !out.status.success() {
            bail!(
                "git {} failed: {}",
                args.first().copied().unwrap_or_default(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn ok(&self, args: &[&str]) -> Result<bool> {
        Ok(self.output(args)?.status.success())
    }

    fn unresolved(&self) -> Result<Vec<String>> {
        Ok(self
            .run(&["diff", "--name-only", "--diff-filter=U"])?
            .lines()
            .map(str::to_string)
            .collect())
    }
}

struct Lock(PathBuf);

impl Lock {
    fn take(dir: &Path) -> Result<Self> {
        let path = dir.join(".git").join("pipetrain-bundle.lock");
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .and_then(|mut file| writeln!(file, "{}", std::process::id()))
            .map_err(|_| {
                anyhow!(
                    "another bundle is running in {} (delete {} if it is not)",
                    dir.display(),
                    path.display()
                )
            })?;
        Ok(Self(path))
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

enum Merged {
    Clean,
    Conflict(Vec<String>),
}

fn merge_ref(git: &Git, reference: &str, message: &str) -> Result<Merged> {
    if git.ok(&["merge-base", "--is-ancestor", reference, "HEAD"])? {
        return Ok(Merged::Clean);
    }
    let out = git.output(&["merge", "--no-ff", "--no-edit", "-m", message, reference])?;
    if out.status.success() {
        return Ok(Merged::Clean);
    }
    let files = git.unresolved()?;
    if files.is_empty() {
        bail!(
            "git merge of {reference} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(Merged::Conflict(files))
}

pub fn detect_test(dir: &Path) -> Option<String> {
    let has = |name: &str| dir.join(name).is_file();
    if has("Cargo.toml") {
        return Some("cargo test".to_string());
    }
    if has("package.json")
        && fs::read_to_string(dir.join("package.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .is_some_and(|json| json.pointer("/scripts/test").is_some())
    {
        return Some("npm test".to_string());
    }
    if has("go.mod") {
        return Some("go test ./...".to_string());
    }
    let dotnet = fs::read_dir(dir).ok()?.flatten().any(|entry| {
        let name = entry.file_name().to_string_lossy().to_lowercase();
        name.ends_with(".sln") || name.ends_with(".slnx") || name.ends_with(".csproj")
    });
    dotnet.then(|| "dotnet test".to_string())
}

fn run_test(dir: &Path, command: &str) -> Result<()> {
    let mut shell = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/C", command]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", command]);
        c
    };
    let out = shell
        .current_dir(dir)
        .output()
        .with_context(|| format!("could not start `{command}`"))?;
    if out.status.success() {
        return Ok(());
    }
    let mut text = String::from_utf8_lossy(&out.stdout).to_string();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    let tail: Vec<&str> = text.lines().rev().take(40).collect();
    let tail: Vec<&str> = tail.into_iter().rev().collect();
    bail!(
        "`{command}` failed in {}:\n{}",
        dir.display(),
        tail.join("\n")
    )
}

fn test_command(opts: &PackOptions, cfg: &Config, repo: &str, dir: &Path) -> Option<String> {
    if opts.no_test {
        return None;
    }
    opts.test
        .clone()
        .or_else(|| cfg.merge.bundle_test_for(repo).map(str::to_string))
        .or_else(|| detect_test(dir))
}

fn pr_body(group: &Group, test: Option<&str>) -> String {
    let mut body = format!(
        "Bundle of {} PRs into `{}`, merged locally in order, one CI and one merge:\n\n",
        group.members.len(),
        group.base
    );
    for member in &group.members {
        body.push_str(&format!("- {} {}\n", member.id, member.title));
    }
    match test {
        Some(command) => body.push_str(&format!("\nLocal test before push: `{command}`\n")),
        None => body.push_str("\nNo local test ran; CI decides.\n"),
    }
    body
}

fn stop(group: &mut Group, detail: String) -> Result<()> {
    group.status = Status::Stopped;
    group.detail = detail;
    Ok(())
}

fn fail(group: &mut Group, detail: String) -> Result<()> {
    group.status = Status::Failed;
    group.detail = detail;
    Ok(())
}

fn assemble(git: &Git, group: &mut Group) -> Result<Option<Vec<String>>> {
    if git.dir.join(".git").join("MERGE_HEAD").is_file() {
        let left = git.unresolved()?;
        if !left.is_empty() {
            return Ok(Some(left));
        }
        git.run(&["commit", "--no-edit", "--quiet"])?;
        group.steps.push("committed the resolved merge".to_string());
    }
    let mut refspecs = vec![format!(
        "+refs/heads/{0}:refs/remotes/origin/{0}",
        group.base
    )];
    refspecs.extend(
        group
            .members
            .iter()
            .map(|m| format!("+refs/pull/{0}/head:refs/pipetrain/pr/{0}", m.number)),
    );
    let mut fetch = vec!["fetch", "--quiet", "--force", "origin"];
    fetch.extend(refspecs.iter().map(String::as_str));
    git.run(&fetch)?;
    let remote_branch = format!("+refs/heads/{0}:refs/remotes/origin/{0}", group.branch);
    let _ = git.ok(&["fetch", "--quiet", "--force", "origin", &remote_branch]);
    let base_ref = format!("refs/remotes/origin/{}", group.base);
    let local = format!("refs/heads/{}", group.branch);
    if git.ok(&["rev-parse", "--verify", "--quiet", &local])? {
        git.run(&["checkout", "--quiet", &group.branch])?;
    } else {
        git.run(&["checkout", "--quiet", "-B", &group.branch, &base_ref])?;
        group
            .steps
            .push(format!("created {} from {}", group.branch, group.base));
    }
    fs::write(
        git.dir.join(".git").join("info").join("attributes"),
        UNION_ATTRIBUTES,
    )
    .or_else(|_| {
        fs::create_dir_all(git.dir.join(".git").join("info"))?;
        fs::write(
            git.dir.join(".git").join("info").join("attributes"),
            UNION_ATTRIBUTES,
        )
    })?;
    let base_message = format!("Merge {} into {}", group.base, group.branch);
    if let Merged::Conflict(files) = merge_ref(git, &base_ref, &base_message)? {
        return Ok(Some(files));
    }
    for member in group.members.clone() {
        let reference = format!("refs/pipetrain/pr/{}", member.number);
        let message = format!("Merge {}: {}", member.id, member.title);
        match merge_ref(git, &reference, &message)? {
            Merged::Clean => group.steps.push(format!("merged {}", member.id)),
            Merged::Conflict(files) => {
                group
                    .steps
                    .push(format!("conflict while merging {}", member.id));
                return Ok(Some(files));
            }
        }
    }
    Ok(None)
}

fn wait_ci(
    client: &mut Client,
    cfg: &Config,
    key: &PrKey,
    pushed: &str,
    timeout: Duration,
) -> Result<std::result::Result<Review, String>> {
    let started = Instant::now();
    loop {
        let pr = client
            .pr(key)?
            .ok_or_else(|| anyhow!("{key} disappeared"))?;
        let elapsed = started.elapsed();
        if pr.head_sha == pushed {
            match pr.checks {
                Checks::Success => return Ok(Ok(pr.review)),
                Checks::Failure => {
                    return Ok(Err(format!(
                        "CI failed on the bundle: {}",
                        pr.failed_checks.join(", ")
                    )));
                }
                Checks::Missing if elapsed >= CI_START_GRACE => {
                    if cfg.allows_missing_checks(&key.slug()) {
                        return Ok(Ok(pr.review));
                    }
                    return Ok(Err("no checks reported on the bundle".to_string()));
                }
                Checks::Missing | Checks::Pending => {}
            }
        }
        if elapsed >= timeout {
            return Ok(Err(format!(
                "CI still running after {} min; run the same command again to keep waiting",
                timeout.as_secs() / 60
            )));
        }
        crate::progress::phase(&format!("waiting for CI on {key} ({}s)", elapsed.as_secs()));
        std::thread::sleep(CI_POLL);
    }
}

fn close_members(client: &mut Client, group: &mut Group, pr_id: &str, sha: &str) {
    for member in group.members.clone() {
        let Some(key) = PrKey::parse(&member.id) else {
            continue;
        };
        let slug = key.slug();
        match client.live_pr(&slug, member.number) {
            Ok(live) if live.merged => {
                group
                    .steps
                    .push(format!("{} marked merged by GitHub", member.id));
            }
            Ok(live) if live.open => {
                let note = format!("Included in the bundle {pr_id}, merged as {sha}.");
                let closed = client
                    .comment_pr(&slug, member.number, &note)
                    .and_then(|()| client.close_pr(&slug, member.number));
                match closed {
                    Ok(()) => group
                        .steps
                        .push(format!("{} closed as included in {pr_id}", member.id)),
                    Err(error) => group
                        .steps
                        .push(format!("{} left open: {error}", member.id)),
                }
            }
            Ok(_) => group.steps.push(format!("{} already closed", member.id)),
            Err(error) => group
                .steps
                .push(format!("{} not checked: {error}", member.id)),
        }
    }
}

fn run_group(
    opts: &PackOptions,
    cfg: &Config,
    client: &mut Client,
    header: &str,
    group: &mut Group,
) -> Result<()> {
    let dir = workdir_for(opts, &group.repo)?;
    if !dir.join(".git").is_dir() {
        fs::create_dir_all(&dir)?;
        let git = Git {
            dir: dir.clone(),
            header: header.to_string(),
        };
        let url = format!("https://github.com/{}.git", group.repo);
        git.run(&["clone", "--quiet", &url, "."])?;
        group.steps.push(format!("cloned into {}", dir.display()));
    }
    let git = Git {
        dir: dir.clone(),
        header: header.to_string(),
    };
    let _lock = Lock::take(&dir)?;
    if let Some(files) = assemble(&git, group)? {
        return stop(
            group,
            format!(
                "code conflict in {}: {}. Resolve and `git add` the files there, then run the same command again",
                dir.display(),
                files.join(", ")
            ),
        );
    }
    let head = git.run(&["rev-parse", "HEAD"])?;
    let remote = git
        .run(&[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/remotes/origin/{}", group.branch),
        ])
        .ok();
    let already_pushed = remote.as_deref() == Some(head.as_str());
    let test = test_command(opts, cfg, &group.repo, &dir);
    if !already_pushed {
        if let Some(command) = &test {
            crate::progress::phase(&format!("testing {} with `{command}`", group.repo));
            if let Err(error) = run_test(&dir, command) {
                return fail(group, format!("{error:#}\nnothing was pushed"));
            }
            group.steps.push(format!("local test passed: {command}"));
        } else {
            group
                .steps
                .push("no local test found; CI decides".to_string());
        }
        let refspec = format!("HEAD:refs/heads/{}", group.branch);
        git.run(&["push", "--quiet", "origin", &refspec])?;
        group.steps.push(format!(
            "pushed {} ({})",
            group.branch,
            &head[..7.min(head.len())]
        ));
    }
    let number = match client.open_pr_from(&group.repo, &group.branch, &group.base)? {
        Some(number) => number,
        None => {
            let title = format!(
                "Bundle {}: {} PRs into {}",
                group.branch,
                group.members.len(),
                group.base
            );
            let body = pr_body(group, test.as_deref());
            if let PrWrite::Created =
                client.create_pr(&group.repo, &title, &group.branch, &group.base, &body)?
            {
                group.steps.push("opened the bundle PR".to_string());
            }
            client
                .open_pr_from(&group.repo, &group.branch, &group.base)?
                .ok_or_else(|| anyhow!("the bundle PR was not found after opening it"))?
        }
    };
    let pr_id = format!("{}#{number}", group.repo);
    group.pr = Some(pr_id.clone());
    if opts.no_merge {
        group.status = Status::Done;
        group.detail = format!("{pr_id} is open; merge it after review");
        return Ok(());
    }
    let key = PrKey::parse(&pr_id).ok_or_else(|| anyhow!("bad id {pr_id}"))?;
    let timeout = Duration::from_secs(opts.ci_timeout_minutes.saturating_mul(60));
    let review = match wait_ci(client, cfg, &key, &head, timeout)? {
        Ok(review) => review,
        Err(detail) if detail.starts_with("CI still running") => return stop(group, detail),
        Err(detail) => return fail(group, detail),
    };
    group.steps.push("CI green on the bundle".to_string());
    if cfg.require_approval && review != Review::Approved {
        return stop(
            group,
            format!("{pr_id} needs an approval; approve it and run the same command again"),
        );
    }
    let method = opts.method.clone().unwrap_or_else(|| "merge".to_string());
    let sha = match client.merge_pr(&group.repo, number, &head, &method) {
        Ok(sha) => sha,
        Err(error) => return fail(group, format!("merge of {pr_id} failed: {error}")),
    };
    group.steps.push(format!(
        "merged {pr_id} with {method} ({})",
        &sha[..7.min(sha.len())]
    ));
    group.merge_sha = Some(sha.clone());
    close_members(client, group, &pr_id, &sha);
    group.status = Status::Done;
    Ok(())
}

pub fn render(report: &Report) -> String {
    if report.groups.is_empty() {
        return "nothing to bundle: no repo has 2 or more PRs that can go together\n".to_string();
    }
    let mut out = String::new();
    if !report.applied {
        out.push_str("dry run, nothing was written; pass --apply to do it\n\n");
    }
    for group in &report.groups {
        out.push_str(&format!(
            "{}  base {}  branch {}  [{}]\n",
            group.repo,
            group.base,
            group.branch,
            serde_json::to_value(group.status)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_default()
        ));
        for (index, member) in group.members.iter().enumerate() {
            let tolerated = if member.tolerated.is_empty() {
                String::new()
            } else {
                format!(" ({}; solved in the bundle)", member.tolerated.join(", "))
            };
            out.push_str(&format!(
                "  {}. {} {}{tolerated}\n",
                index + 1,
                member.id,
                member.title
            ));
        }
        for step in &group.steps {
            out.push_str(&format!("  - {step}\n"));
        }
        if !group.detail.is_empty() {
            out.push_str(&format!("  {}\n", group.detail));
        }
    }
    out
}

fn planned_steps(group: &mut Group, opts: &PackOptions, cfg: &Config) {
    let test = if opts.no_test {
        "skip the local test".to_string()
    } else {
        match opts
            .test
            .as_deref()
            .or(cfg.merge.bundle_test_for(&group.repo))
        {
            Some(command) => format!("run `{command}` locally"),
            None => "run the detected local test (cargo, npm, go or dotnet), if any".to_string(),
        }
    };
    group.steps = vec![
        format!("create {} from {}", group.branch, group.base),
        format!(
            "merge the {} PRs in this order; markdown conflicts are joined, code conflicts stop and ask",
            group.members.len()
        ),
        test,
        format!("push and open one PR {} -> {}", group.branch, group.base),
    ];
    if !opts.no_merge {
        group.steps.push(format!(
            "wait for its CI, merge it with {} and close the source PRs as included",
            opts.method.as_deref().unwrap_or("merge")
        ));
    }
}

fn ask(text: &str) -> String {
    eprintln!("{text}");
    eprint!("Build, push and merge these bundles? Type yes: ");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    line
}

pub fn run(opts: PackOptions) -> Result<i32> {
    let interactive = std::io::stdin().is_terminal();
    if gate(opts.apply, opts.yes, interactive, None) == Gate::Refuse {
        bail!("refusing to write without a terminal: pass --yes");
    }
    let json = opts.plan.json;
    let (plan, mut client, cfg) = build_plan_with_config(&opts.plan)?;
    let mut groups = select(&plan, &cfg, &mut client)?;
    for group in &mut groups {
        planned_steps(group, &opts, &cfg);
    }
    let mut report = Report {
        schema: 1,
        applied: false,
        groups,
    };
    let print = |report: &Report| -> Result<()> {
        if json {
            println!("{}", serde_json::to_string_pretty(report)?);
        } else {
            print!("{}", render(report));
        }
        Ok(())
    };
    if !opts.apply || report.groups.is_empty() {
        print(&report)?;
        return Ok(0);
    }
    let answer = if opts.yes {
        None
    } else {
        Some(ask(&render(&report)))
    };
    if gate(true, opts.yes, interactive, answer.as_deref()) != Gate::Proceed {
        eprintln!("aborted, nothing was written");
        return Ok(1);
    }
    let token = crate::github::token()?;
    let header = format!(
        "AUTHORIZATION: basic {}",
        base64(format!("x-access-token:{token}").as_bytes())
    );
    report.applied = true;
    let mut seen: BTreeMap<String, ()> = BTreeMap::new();
    for group in &mut report.groups {
        group.steps.clear();
        if seen.insert(group.repo.to_lowercase(), ()).is_some() {
            group.status = Status::Stopped;
            group.detail =
                "another base of this repo is bundled in this run; run again for it".to_string();
            continue;
        }
        if let Err(error) = run_group(&opts, &cfg, &mut client, &header, group) {
            group.status = Status::Failed;
            group.detail = format!("{error:#}");
        }
    }
    print(&report)?;
    let code = if report.groups.iter().any(|g| g.status == Status::Failed) {
        1
    } else if report.groups.iter().any(|g| g.status == Status::Stopped) {
        EXIT_STOPPED
    } else {
        0
    };
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_rfc_vectors() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn behind_conflict_and_pending_are_solved_in_the_bundle_the_rest_is_not() {
        assert!(tolerable("branch behind its base, update it"));
        assert!(tolerable("merge conflict"));
        assert!(tolerable("merge conflict (DIRTY)"));
        assert!(tolerable("checks pending"));
        assert!(tolerable("conflicts with acme/api#1 after it merges: a.rs"));
        assert!(!tolerable("not approved"));
        assert!(!tolerable("draft"));
        assert!(!tolerable("changes requested"));
        assert!(!tolerable("checks failing: build"));
    }

    #[test]
    fn the_local_test_is_detected_from_the_repo_root() {
        let dir = std::env::temp_dir().join(format!("pipetrain-pack-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(detect_test(&dir), None);
        fs::write(dir.join("package.json"), r#"{"scripts":{"build":"x"}}"#).unwrap();
        assert_eq!(detect_test(&dir), None);
        fs::write(dir.join("package.json"), r#"{"scripts":{"test":"x"}}"#).unwrap();
        assert_eq!(detect_test(&dir).as_deref(), Some("npm test"));
        fs::write(dir.join("App.sln"), "").unwrap();
        assert_eq!(detect_test(&dir).as_deref(), Some("npm test"));
        fs::write(dir.join("Cargo.toml"), "").unwrap();
        assert_eq!(detect_test(&dir).as_deref(), Some("cargo test"));
        let _ = fs::remove_dir_all(&dir);
    }
}
