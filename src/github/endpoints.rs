use std::collections::BTreeMap;

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use super::cached;
use super::client::Client;
use super::error::ApiError;
use super::parse::{parse_files, parse_pr, parse_search, review_at_head};
use crate::model::{ChangedFile, Pr, PrKey, PrState};
use crate::planner::DepState;

const FILE_PAGES: u32 = 3;
const BRANCH_PAGES: u32 = 5;
const SEARCH_PAGE: u32 = 20;
const SEARCH_RETRIES: u32 = 2;

#[derive(Debug, Clone, Default)]
pub struct BranchRequirements {
    pub required_checks: Vec<String>,
    pub strict: bool,
    pub linear_history: bool,
    pub allowed_merge_methods: Vec<Vec<String>>,
    pub unverifiable: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchWrite {
    Created,
    AlreadyExists,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrWrite {
    Created,
    AlreadyExists,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LivePr {
    pub open: bool,
    pub merged: bool,
    pub head_sha: String,
    pub base: String,
    pub mergeable_state: String,
    pub merge_commit_sha: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub id: u64,
    pub workflow_id: u64,
    pub name: String,
    pub path: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub url: String,
}

#[derive(Default, Clone)]
pub(crate) struct RunListing {
    pub runs: Vec<Run>,
    pub attempts: BTreeMap<u64, u64>,
}

impl RunListing {
    fn record(&mut self, entry: &Value, sha: &str, push_only: bool) -> bool {
        if entry
            .get("head_sha")
            .is_some_and(|value| value.as_str() != Some(sha))
        {
            return false;
        }
        let run = parse_run(entry);
        let attempt = entry.get("run_attempt");
        let number = attempt.and_then(Value::as_u64).unwrap_or_default();
        let unique = self.attempts.insert(run.id, number).is_none();
        let valid = unique
            && run.id != 0
            && !run.status.is_empty()
            && (push_only || !run.path.is_empty())
            && (attempt.is_none() || number > 0);
        self.runs.push(run);
        valid
    }
}

fn parse_run(value: &Value) -> Run {
    let text = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let number = |key: &str| value.get(key).and_then(Value::as_u64).unwrap_or_default();
    Run {
        id: number("id"),
        workflow_id: number("workflow_id"),
        name: text("name"),
        path: text("path"),
        status: text("status"),
        conclusion: value
            .get("conclusion")
            .and_then(Value::as_str)
            .map(str::to_string),
        url: text("html_url"),
    }
}

fn encode_path(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                out.push(char::from(byte));
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

const PR_FIELDS: &str = "number title url body headRefName baseRefName baseRef { target { oid } } headRefOid isDraft state reviewDecision mergeable mergeStateStatus author { login } labels(first: 50) { nodes { name } } repository { name owner { login } defaultBranchRef { name } } latestOpinionatedReviews(first: 20, writersOnly: true) { nodes { state commit { oid } } } commits(last: 1) { nodes { commit { oid statusCheckRollup { state contexts(first: 100) { nodes { __typename ... on CheckRun { name conclusion status detailsUrl } ... on StatusContext { context state targetUrl } } } } } } }";

struct OpenSearch {
    prs: Vec<Pr>,
    received: u64,
    total: Option<u64>,
}

impl Client {
    pub fn open_prs(&mut self, org: &str) -> Result<Vec<Pr>> {
        let result = self.open_prs_retrying(org);
        self.bypass_http(false);
        result
    }

    fn open_prs_retrying(&mut self, org: &str) -> Result<Vec<Pr>> {
        let mut retried = 0;
        loop {
            let found = self.search_open_prs(org)?;
            let Some(total) = found.total.filter(|total| found.received < *total) else {
                return Ok(found.prs);
            };
            if retried >= SEARCH_RETRIES {
                return Err(anyhow!(
                    "GitHub returned {} of {total} open PRs in {org} (the search was cut short). Try again in a minute, or run with --verbose.",
                    found.received
                ));
            }
            retried += 1;
            self.bypass_http(true);
            crate::progress::line(&format!(
                "GitHub returned {} of {total} open PRs in {org}: searching again (retry {retried} of {SEARCH_RETRIES})",
                found.received
            ));
            self.pause_before_search_retry(retried - 1);
        }
    }

    fn search_open_prs(&mut self, org: &str) -> Result<OpenSearch> {
        let query = format!(
            "query($q: String!, $after: String) {{ search(query: $q, type: ISSUE, first: {SEARCH_PAGE}, after: $after) {{ issueCount pageInfo {{ hasNextPage endCursor }} nodes {{ ... on PullRequest {{ {PR_FIELDS} }} }} }} }}"
        );
        let search = format!("org:{org} is:pr is:open archived:false");
        let mut after = Value::Null;
        let mut all = Vec::new();
        let mut received = 0u64;
        let mut total = None;
        let mut first_page = true;
        loop {
            let response = self.graphql(
                &format!("search open PRs in {org}"),
                &query,
                json!({ "q": search, "after": after }),
            )?;
            all.extend(parse_search(&response));
            received += response
                .pointer("/data/search/nodes")
                .and_then(|v| v.as_array())
                .map_or(0, |nodes| nodes.len() as u64);
            if first_page {
                total = response
                    .pointer("/data/search/issueCount")
                    .and_then(|v| v.as_u64());
                first_page = false;
            }
            let page = response.pointer("/data/search/pageInfo");
            let more = page
                .and_then(|p| p.get("hasNextPage"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if !more {
                break;
            }
            after = page
                .and_then(|p| p.get("endCursor"))
                .cloned()
                .unwrap_or(Value::Null);
        }
        Ok(OpenSearch {
            prs: all,
            received,
            total,
        })
    }

    pub fn open_prs_with_head(&mut self, key: &PrKey, branch: &str) -> Result<Vec<Pr>> {
        let query = format!(
            "query($o: String!, $r: String!, $h: String!) {{ repository(owner: $o, name: $r) {{ pullRequests(states: OPEN, headRefName: $h, first: 5) {{ nodes {{ {PR_FIELDS} }} }} }} }}"
        );
        let response = self.graphql(
            &format!("find the open PR whose head is {branch} in {}", key.slug()),
            &query,
            json!({ "o": key.org, "r": key.repo, "h": branch }),
        )?;
        Ok(response
            .pointer("/data/repository/pullRequests/nodes")
            .and_then(Value::as_array)
            .map(|nodes| nodes.iter().filter_map(parse_pr).collect())
            .unwrap_or_default())
    }

    pub fn viewer_login(&mut self) -> Result<String> {
        let response = self.graphql(
            "read the token's login",
            "query { viewer { login } }",
            json!({}),
        )?;
        response
            .pointer("/data/viewer/login")
            .and_then(|v| v.as_str())
            .map(str::to_lowercase)
            .ok_or_else(|| anyhow!("GitHub did not return the login of the token"))
    }

    pub fn repo_admin_permission(&mut self, slug: &str) -> Result<bool> {
        let response = self.rest(&format!("/repos/{slug}"))?;
        Ok(response
            .pointer("/permissions/admin")
            .and_then(Value::as_bool)
            == Some(true))
    }

    pub fn viewer_can_merge_as_admin(&mut self, key: &PrKey) -> Result<bool> {
        let response = self.graphql(
            &format!("read admin merge permission for {key}"),
            "query($o: String!, $r: String!, $n: Int!) { repository(owner: $o, name: $r) { pullRequest(number: $n) { viewerCanMergeAsAdmin } } }",
            json!({"o": key.org, "r": key.repo, "n": key.number}),
        )?;
        response
            .pointer("/data/repository/pullRequest/viewerCanMergeAsAdmin")
            .and_then(Value::as_bool)
            .ok_or_else(|| anyhow!("GitHub did not return admin merge permission for {key}"))
    }

    pub fn branch_requirements(&mut self, slug: &str, branch: &str) -> Result<BranchRequirements> {
        let branch = encode_path(branch).replace('/', "%2F");
        let path = format!("/repos/{slug}/branches/{branch}/protection");
        let reply = self.get(&path)?;
        let mut requirements = BranchRequirements::default();
        if reply.status != 404 {
            let body = reply.into_body(&path).map_err(|error| self.redact(error))?;
            if !body.is_object() {
                return Err(anyhow!(
                    "GitHub did not return branch protection for {slug}@{branch}"
                ));
            }
            if let Some(checks) = body.get("required_status_checks").filter(|v| !v.is_null()) {
                if !checks.is_object()
                    || !(checks.get("contexts").is_some() || checks.get("checks").is_some())
                {
                    return Err(anyhow!(
                        "GitHub did not return required_status_checks contexts for {slug}@{branch}"
                    ));
                }
                for (field, nested) in [("contexts", false), ("checks", true)] {
                    if let Some(values) = checks.get(field) {
                        let values = values.as_array().ok_or_else(|| {
                            anyhow!("GitHub returned invalid required_status_checks.{field}")
                        })?;
                        for value in values {
                            let name = if nested {
                                value.get("context")
                            } else {
                                Some(value)
                            }
                            .and_then(Value::as_str)
                            .filter(|name| !name.is_empty())
                            .ok_or_else(|| {
                                anyhow!("GitHub returned a required status check without a context")
                            })?;
                            requirements.required_checks.push(name.to_string());
                        }
                    }
                }
                requirements.strict = checks.get("strict").and_then(Value::as_bool) == Some(true);
            }
            requirements.linear_history = body
                .pointer("/required_linear_history/enabled")
                .and_then(Value::as_bool)
                == Some(true);
            for name in [
                "required_signatures",
                "required_conversation_resolution",
                "lock_branch",
            ] {
                if body
                    .pointer(&format!("/{name}/enabled"))
                    .and_then(Value::as_bool)
                    == Some(true)
                {
                    requirements.unverifiable.push(name.to_string());
                }
            }
        }
        let rules = self.rest(&format!("/repos/{slug}/rules/branches/{branch}"))?;
        let rules = rules
            .as_array()
            .ok_or_else(|| anyhow!("GitHub did not return branch rules for {slug}@{branch}"))?;
        for rule in rules {
            let name = rule.get("type").and_then(Value::as_str).ok_or_else(|| {
                anyhow!("GitHub returned a branch rule without a type for {slug}@{branch}")
            })?;
            match name {
                "required_status_checks" => {
                    let checks = rule.pointer("/parameters/required_status_checks").and_then(Value::as_array)
                        .ok_or_else(|| anyhow!("GitHub did not return required_status_checks contexts for {slug}@{branch}"))?;
                    for check in checks {
                        let name = check
                            .get("context")
                            .and_then(Value::as_str)
                            .filter(|name| !name.is_empty())
                            .ok_or_else(|| {
                                anyhow!("GitHub returned a required status check without a context")
                            })?;
                        requirements.required_checks.push(name.to_string());
                    }
                    requirements.strict |= rule
                        .pointer("/parameters/strict_required_status_checks_policy")
                        .and_then(Value::as_bool)
                        == Some(true);
                }
                "pull_request" => {
                    if rule
                        .pointer("/parameters/required_review_thread_resolution")
                        .and_then(Value::as_bool)
                        == Some(true)
                    {
                        requirements
                            .unverifiable
                            .push("required_review_thread_resolution".to_string());
                    }
                    if let Some(methods) = rule.pointer("/parameters/allowed_merge_methods") {
                        let methods = methods.as_array().ok_or_else(|| {
                            anyhow!("GitHub returned invalid allowed_merge_methods")
                        })?;
                        requirements.allowed_merge_methods.push(
                            methods
                                .iter()
                                .map(|method| {
                                    method.as_str().map(str::to_string).ok_or_else(|| {
                                        anyhow!("GitHub returned an invalid allowed merge method")
                                    })
                                })
                                .collect::<Result<Vec<_>>>()?,
                        );
                    }
                }
                "required_linear_history" => requirements.linear_history = true,
                "deletion" | "non_fast_forward" | "creation" | "update" => {}
                other => requirements.unverifiable.push(other.to_string()),
            }
        }
        requirements.unverifiable.sort();
        requirements.unverifiable.dedup();
        requirements.required_checks.sort();
        requirements.required_checks.dedup();
        Ok(requirements)
    }

    pub fn behind_by(&mut self, slug: &str, base: &str, head_sha: &str) -> Result<u64> {
        let base = encode_path(base).replace('/', "%2F");
        let head = encode_path(head_sha).replace('/', "%2F");
        let response = self.rest(&format!("/repos/{slug}/compare/{base}...{head}"))?;
        response
            .get("behind_by")
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow!("GitHub did not return behind_by for {slug}@{base}...{head}"))
    }

    pub fn pr(&mut self, key: &PrKey) -> Result<Option<Pr>> {
        let response = self.read_pull(key)?;
        Ok(response
            .pointer("/data/repository/pullRequest")
            .and_then(parse_pr))
    }

    pub(crate) fn pr_with_check_head(
        &mut self,
        key: &PrKey,
    ) -> Result<Option<(Pr, Option<String>)>> {
        let response = self.read_pull(key)?;
        Ok(response
            .pointer("/data/repository/pullRequest")
            .and_then(|node| {
                let mut pr = parse_pr(node)?;
                pr.review = review_at_head(node, &pr.head_sha);
                let oid = node
                    .pointer("/commits/nodes/0/commit/oid")
                    .and_then(Value::as_str);
                Some((pr, oid.map(str::to_owned)))
            }))
    }

    fn read_pull(&mut self, key: &PrKey) -> Result<Value> {
        let query = format!(
            "query($o: String!, $r: String!, $n: Int!) {{ repository(owner: $o, name: $r) {{ pullRequest(number: $n) {{ {PR_FIELDS} }} }} }}"
        );
        self.graphql(
            &format!("read {key}"),
            &query,
            json!({ "o": key.org, "r": key.repo, "n": key.number }),
        )
    }

    pub fn repo_in_org(&mut self, org: &str, repo: &str) -> Result<Option<String>> {
        let path = format!("/repos/{org}/{repo}");
        let reply = self.get(&path)?;
        if reply.status == 404 {
            return Ok(None);
        }
        let body = reply.into_body(&path).map_err(|error| self.redact(error))?;
        let owner = body.pointer("/owner/login").and_then(|v| v.as_str());
        let name = body.get("name").and_then(|v| v.as_str());
        Ok(Some(match (owner, name) {
            (Some(owner), Some(name)) => format!("{owner}/{name}"),
            _ => format!("{org}/{repo}"),
        }))
    }

    pub fn dep_state(&mut self, key: &PrKey) -> Result<DepState> {
        Ok(match self.pr(key)? {
            None => DepState::Missing,
            Some(pr) => match pr.state {
                PrState::Merged => DepState::Merged,
                PrState::Closed => DepState::Closed,
                PrState::Open => DepState::Open,
            },
        })
    }

    pub fn files(
        &mut self,
        key: &PrKey,
        head_sha: &str,
        base_sha: &str,
    ) -> Result<(Vec<ChangedFile>, bool)> {
        let slug = key.slug();
        let number = key.number.to_string();
        let parts = [number.as_str(), base_sha, head_sha];
        let usable = !head_sha.is_empty() && !base_sha.is_empty();
        if usable
            && let Some(found) = self
                .cache
                .get(&slug, "files", &parts)
                .and_then(|value| cached::files_from(&value))
        {
            return Ok(found);
        }
        let (files, complete) = self.fetch_files(key)?;
        if usable && cached::storable(&files) {
            let value = cached::files_value(&files, complete);
            self.cache.put(&slug, "files", &parts, &value);
        }
        Ok((files, complete))
    }

    fn fetch_files(&mut self, key: &PrKey) -> Result<(Vec<ChangedFile>, bool)> {
        let mut files = Vec::new();
        let mut complete = true;
        for page in 1..=FILE_PAGES {
            let value = self.rest(&format!(
                "/repos/{}/{}/pulls/{}/files?per_page=100&page={page}",
                key.org, key.repo, key.number
            ))?;
            let got = parse_files(&value);
            let full = value.as_array().is_some_and(|a| a.len() == 100);
            files.extend(got);
            if !full {
                break;
            }
            if page == FILE_PAGES {
                complete = false;
            }
        }
        Ok((files, complete))
    }

    pub fn push_files(&mut self, key: &PrKey, head_sha: &str) -> Result<Vec<String>> {
        let metadata = self.rest(&format!("/repos/{}/pulls/{}", key.slug(), key.number))?;
        if metadata.pointer("/head/sha").and_then(Value::as_str) != Some(head_sha) {
            anyhow::bail!("the PR head changed while reading push files");
        }
        let total = metadata
            .get("changed_files")
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow!("the PR changed_files total is unavailable"))?;
        if total > 300 {
            anyhow::bail!("the PR has more than 300 changed files ({total})");
        }
        let mut paths = std::collections::BTreeSet::new();
        let mut filenames = std::collections::BTreeSet::new();
        let mut count = 0;
        for page in 1..=FILE_PAGES + 1 {
            let value = self.rest(&format!(
                "/repos/{}/pulls/{}/files?per_page=100&page={page}",
                key.slug(),
                key.number
            ))?;
            let files = value
                .as_array()
                .ok_or_else(|| anyhow!("the PR file list is unreadable"))?;
            for file in files {
                let name = file
                    .get("filename")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty())
                    .ok_or_else(|| anyhow!("a changed filename is missing"))?;
                if !filenames.insert(name.to_string()) {
                    anyhow::bail!("the PR file pagination contains duplicate filenames");
                }
                paths.insert(name.to_string());
                match file.get("previous_filename") {
                    Some(Value::String(previous)) if !previous.is_empty() => {
                        paths.insert(previous.clone());
                    }
                    None if file.get("status").and_then(Value::as_str) != Some("renamed") => {}
                    _ => anyhow::bail!("a renamed file's previous filename is unavailable"),
                }
            }
            count += files.len() as u64;
            if count > total || files.len() > 100 {
                anyhow::bail!("the PR file pagination does not match its changed_files total");
            }
            if files.len() < 100 {
                if count != total {
                    anyhow::bail!(
                        "the PR file list is incomplete: read {count} of {total} changed files"
                    );
                }
                return Ok(paths.into_iter().collect());
            }
        }
        anyhow::bail!("the PR file pagination did not finish")
    }

    pub fn default_branch_sha(&mut self, slug: &str) -> Result<String> {
        let (owner, name) = slug
            .split_once('/')
            .ok_or_else(|| anyhow!("bad repo slug {slug}"))?;
        let query = "query($o: String!, $r: String!) { repository(owner: $o, name: $r) { defaultBranchRef { target { oid } } } }";
        let response = self.graphql(
            &format!("read the default branch of {slug}"),
            query,
            json!({ "o": owner, "r": name }),
        )?;
        let sha = response
            .pointer("/data/repository/defaultBranchRef/target/oid")
            .and_then(|oid| oid.as_str());
        match sha {
            Some(oid) => Ok(oid.to_string()),
            None => Err(ApiError::NotFound {
                what: format!("the default branch of {slug}"),
            }
            .into()),
        }
    }

    pub fn branch_sha(&mut self, slug: &str, branch: &str) -> Result<String> {
        let value = self.rest(&format!(
            "/repos/{slug}/git/ref/heads/{}",
            encode_path(branch)
        ))?;
        match value.pointer("/object/sha").and_then(|sha| sha.as_str()) {
            Some(sha) => Ok(sha.to_string()),
            None => Err(ApiError::NotFound {
                what: format!("branch {branch} of {slug}"),
            }
            .into()),
        }
    }

    pub fn create_branch(
        &mut self,
        slug: &str,
        branch: &str,
        sha: &str,
    ) -> Result<BranchWrite, ApiError> {
        let path = format!("/repos/{slug}/git/refs");
        let body = json!({ "ref": format!("refs/heads/{branch}"), "sha": sha });
        let reply = self.post_json(&path, &body)?;
        if reply.status == 422
            && reply
                .message()
                .to_lowercase()
                .contains("reference already exists")
        {
            return Ok(BranchWrite::AlreadyExists);
        }
        reply
            .into_write(&format!("POST {path}"))
            .map_err(|error| self.redact(error))?;
        Ok(BranchWrite::Created)
    }

    pub fn branch_tip(&mut self, slug: &str, branch: &str) -> Result<Option<String>> {
        let path = format!("/repos/{slug}/git/ref/heads/{}", encode_path(branch));
        let reply = self.get(&path)?;
        if reply.status == 404 {
            return Ok(None);
        }
        let body = reply.into_body(&path).map_err(|error| self.redact(error))?;
        Ok(body
            .pointer("/object/sha")
            .and_then(Value::as_str)
            .map(str::to_string))
    }

    pub fn contains_commit(
        &mut self,
        slug: &str,
        branch_sha: &str,
        base_sha: &str,
    ) -> Result<bool> {
        Ok(self
            .commit_inclusion(slug, branch_sha, base_sha)?
            .unwrap_or(false))
    }

    pub(crate) fn commit_inclusion(
        &mut self,
        slug: &str,
        branch_sha: &str,
        base_sha: &str,
    ) -> Result<Option<bool>> {
        if branch_sha == base_sha {
            return Ok(Some(true));
        }
        let value = self.rest(&format!(
            "/repos/{slug}/compare/{base_sha}...{branch_sha}?per_page=1"
        ))?;
        Ok(match value["status"].as_str() {
            Some("ahead" | "identical") => Some(true),
            Some("behind" | "diverged") => Some(false),
            _ => None,
        })
    }

    pub(crate) fn bump_pr_from(
        &mut self,
        slug: &str,
        branch: &str,
        base: &str,
    ) -> Result<Option<u64>> {
        let owner = slug.split('/').next().unwrap_or_default();
        let pulls = self.rest(&format!(
            "/repos/{slug}/pulls?state=all&head={}&base={}&per_page=2",
            encode_path(&format!("{owner}:{branch}")),
            encode_path(base)
        ))?;
        match pulls.as_array().map(Vec::as_slice) {
            Some([]) => Ok(None),
            Some([pr]) => Ok(Some(
                pr["number"]
                    .as_u64()
                    .ok_or_else(|| anyhow!("missing bump PR number"))?,
            )),
            _ => Err(anyhow!(
                "cannot identify a unique bump PR from {branch} into {base}"
            )),
        }
    }

    pub fn open_pr_from(&mut self, slug: &str, branch: &str, base: &str) -> Result<Option<u64>> {
        let owner = slug.split('/').next().unwrap_or_default();
        let value = self.rest(&format!(
            "/repos/{slug}/pulls?state=open&head={}&base={}&per_page=1",
            encode_path(&format!("{owner}:{branch}")),
            encode_path(base)
        ))?;
        Ok(value
            .as_array()
            .and_then(|list| list.first())
            .and_then(|pr| pr.get("number"))
            .and_then(Value::as_u64))
    }

    pub fn open_pr_into(&mut self, slug: &str, base: &str) -> Result<Option<u64>> {
        let value = self.rest(&format!(
            "/repos/{slug}/pulls?state=open&base={}&per_page=1",
            encode_path(base)
        ))?;
        Ok(value
            .as_array()
            .and_then(|list| list.first())
            .and_then(|pr| pr.get("number"))
            .and_then(Value::as_u64))
    }

    pub fn create_pr(
        &mut self,
        slug: &str,
        title: &str,
        head: &str,
        base: &str,
        body: &str,
    ) -> Result<PrWrite, ApiError> {
        let path = format!("/repos/{slug}/pulls");
        let payload = json!({ "title": title, "head": head, "base": base, "body": body });
        let reply = self.post_json(&path, &payload)?;
        if reply.status == 422
            && reply
                .message()
                .to_lowercase()
                .contains("pull request already exists")
        {
            return Ok(PrWrite::AlreadyExists);
        }
        reply
            .into_write(&format!("POST {path}"))
            .map_err(|error| self.redact(error))?;
        Ok(PrWrite::Created)
    }

    pub fn branch_names(&mut self, slug: &str) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for page in 1..=BRANCH_PAGES {
            let value = self.rest(&format!("/repos/{slug}/branches?per_page=100&page={page}"))?;
            let list = value.as_array().cloned().unwrap_or_default();
            names.extend(
                list.iter()
                    .filter_map(|branch| branch.get("name").and_then(Value::as_str))
                    .map(str::to_string),
            );
            if list.len() < 100 {
                break;
            }
        }
        Ok(names)
    }

    pub fn retarget_pr(&mut self, slug: &str, number: u64, branch: &str) -> Result<(), ApiError> {
        let path = format!("/repos/{slug}/pulls/{number}");
        let reply = self.patch_json(&path, &json!({ "base": branch }))?;
        reply
            .into_write(&format!("PATCH {path}"))
            .map_err(|error| self.redact(error))?;
        Ok(())
    }

    pub fn comment_pr(&mut self, slug: &str, number: u64, body: &str) -> Result<(), ApiError> {
        let path = format!("/repos/{slug}/issues/{number}/comments");
        let reply = self.post_json(&path, &json!({ "body": body }))?;
        reply
            .into_write(&format!("POST {path}"))
            .map_err(|error| self.redact(error))?;
        Ok(())
    }

    pub fn close_pr(&mut self, slug: &str, number: u64) -> Result<(), ApiError> {
        let path = format!("/repos/{slug}/pulls/{number}");
        let reply = self.patch_json(&path, &json!({ "state": "closed" }))?;
        reply
            .into_write(&format!("PATCH {path}"))
            .map_err(|error| self.redact(error))?;
        Ok(())
    }

    pub fn live_pr(&mut self, slug: &str, number: u64) -> Result<LivePr, ApiError> {
        let path = format!("/repos/{slug}/pulls/{number}");
        let body = self
            .get(&path)?
            .into_body(&path)
            .map_err(|error| self.redact(error))?;
        let text = |pointer: &str| {
            body.pointer(pointer)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        Ok(LivePr {
            open: text("/state") == "open",
            merged: body.get("merged").and_then(Value::as_bool).unwrap_or(false),
            head_sha: text("/head/sha"),
            base: text("/base/ref"),
            mergeable_state: text("/mergeable_state"),
            merge_commit_sha: body
                .get("merge_commit_sha")
                .and_then(Value::as_str)
                .map(str::to_string),
        })
    }

    pub fn merge_pr(
        &mut self,
        slug: &str,
        number: u64,
        sha: &str,
        method: &str,
    ) -> Result<String, ApiError> {
        let path = format!("/repos/{slug}/pulls/{number}/merge");
        let body = json!({ "sha": sha, "merge_method": method });
        let reply = self.put_json(&path, &body)?;
        let merged = reply
            .into_write(&format!("PUT {path}"))
            .map_err(|error| self.redact(error))?;
        match merged.get("sha").and_then(Value::as_str) {
            Some(commit) if merged.get("merged").and_then(Value::as_bool) != Some(false) => {
                Ok(commit.to_string())
            }
            _ => Err(ApiError::Other {
                message: format!("GitHub did not confirm the merge of {slug}#{number}"),
            }),
        }
    }

    pub fn workflow_runs(
        &mut self,
        slug: &str,
        sha: &str,
        push_only: bool,
    ) -> Result<(Vec<Run>, bool), ApiError> {
        let mut listing = RunListing::default();
        let complete = self.read_run_pages(slug, sha, push_only, &mut listing, || true)?;
        Ok((listing.runs, complete))
    }

    pub(crate) fn read_run_pages(
        &mut self,
        slug: &str,
        sha: &str,
        push_only: bool,
        listing: &mut RunListing,
        time_left: impl Fn() -> bool,
    ) -> Result<bool, ApiError> {
        let event = if push_only { "&event=push" } else { "" };
        let first = format!("/repos/{slug}/actions/runs?head_sha={sha}{event}&per_page=100");
        let mut path = first.clone();
        let mut first_total = None;
        for page in 1..=10 {
            if !time_left() {
                break;
            }
            let body = self
                .get(&path)?
                .into_body(&path)
                .map_err(|error| self.redact(error))?;
            let Some(entries) = body["workflow_runs"].as_array() else {
                break;
            };
            let total = body["total_count"].as_u64();
            if page == 1 {
                first_total = total;
            }
            let mut valid = entries.len() <= 100
                && total == first_total
                && (body.get("total_count").is_none() || total.is_some());
            for entry in entries {
                valid &= listing.record(entry, sha, push_only);
            }
            let read = listing.runs.len() as u64;
            if !valid || total.is_some_and(|count| read > count) {
                break;
            }
            if total == Some(read) || entries.len() < 100 {
                return Ok(total.is_none_or(|count| count == read));
            }
            path = format!("{first}&page={}", page + 1);
        }
        Ok(false)
    }

    pub fn refresh_runs(&mut self, slug: &str, known: &[Run]) -> Result<Vec<Run>, ApiError> {
        known
            .iter()
            .map(|run| {
                if run.status == "completed" {
                    return Ok(run.clone());
                }
                self.run_by_id(slug, run.id).map(|body| parse_run(&body))
            })
            .collect()
    }

    fn run_by_id(&mut self, slug: &str, id: u64) -> Result<Value, ApiError> {
        let path = format!("/repos/{slug}/actions/runs/{id}");
        self.get(&path)?
            .into_body(&path)
            .map_err(|error| self.redact(error))
    }

    pub(crate) fn refresh_run_listing(
        &mut self,
        slug: &str,
        sha: &str,
        known: &RunListing,
        listing: &mut RunListing,
    ) -> Result<bool, ApiError> {
        for run in &known.runs {
            if run.status == "completed" {
                listing.runs.push(run.clone());
                listing.attempts.insert(run.id, known.attempts[&run.id]);
            } else {
                let entry = self.run_by_id(slug, run.id)?;
                if entry["id"].as_u64() != Some(run.id) || !listing.record(&entry, sha, false) {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    pub fn tree(&mut self, slug: &str, sha: &str) -> Result<(Vec<String>, bool)> {
        if let Some(found) = self
            .cache
            .get(slug, "tree", &[sha])
            .and_then(|value| cached::tree_from(&value))
        {
            return Ok(found);
        }
        let (paths, truncated) = self.fetch_tree(slug, sha)?;
        let value = cached::tree_value(&paths, truncated);
        self.cache.put(slug, "tree", &[sha], &value);
        Ok((paths, truncated))
    }

    fn fetch_tree(&mut self, slug: &str, sha: &str) -> Result<(Vec<String>, bool)> {
        let value = self.rest(&format!("/repos/{slug}/git/trees/{sha}?recursive=1"))?;
        let entries = value["tree"].as_array();
        let mut truncated = value["truncated"].as_bool() != Some(false) || entries.is_none();
        let mut paths = Vec::new();
        for entry in entries.into_iter().flatten() {
            match (
                entry["type"].as_str(),
                entry["path"].as_str().filter(|path| !path.is_empty()),
            ) {
                (Some("blob"), Some(path)) => paths.push(path.to_owned()),
                (Some("tree" | "commit"), Some(_)) => {}
                _ => truncated = true,
            }
        }
        Ok((paths, truncated))
    }

    pub fn blobs(
        &mut self,
        slug: &str,
        sha: &str,
        paths: &[String],
    ) -> Result<Vec<(String, String)>> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let mut known = cached::blob_map(self.cache.get(slug, "blobs", &[sha]));
        let missing = cached::missing(&known, paths);
        if !missing.is_empty() {
            let found = self.fetch_blobs(slug, sha, &missing)?;
            cached::merge(&mut known, &missing, found);
            self.cache
                .put(slug, "blobs", &[sha], &cached::blobs_value(&known));
        }
        Ok(cached::answer(&known, paths))
    }

    pub fn oids(&mut self, slug: &str, sha: &str) -> BTreeMap<String, Option<String>> {
        if sha.is_empty() {
            return BTreeMap::new();
        }
        cached::oid_map(self.cache.get(slug, "oids", &[sha]))
    }

    pub fn store_oids(&mut self, slug: &str, sha: &str, oids: &BTreeMap<String, Option<String>>) {
        if sha.is_empty() {
            return;
        }
        self.cache
            .put(slug, "oids", &[sha], &cached::oids_value(oids));
    }

    fn fetch_blobs(
        &mut self,
        slug: &str,
        sha: &str,
        paths: &[String],
    ) -> Result<Vec<(String, String)>> {
        let (owner, name) = slug
            .split_once('/')
            .ok_or_else(|| anyhow!("bad repo slug {slug}"))?;
        let mut declarations = String::from("$o: String!, $r: String!");
        let mut selections = String::new();
        let mut variables = json!({ "o": owner, "r": name });
        for (i, path) in paths.iter().enumerate() {
            declarations.push_str(&format!(", $e{i}: String!"));
            selections.push_str(&format!(
                "f{i}: object(expression: $e{i}) {{ ... on Blob {{ text }} }} "
            ));
            variables[format!("e{i}")] = Value::String(format!("{sha}:{path}"));
        }
        let query = format!(
            "query({declarations}) {{ repository(owner: $o, name: $r) {{ {selections} }} }}"
        );
        let response = self.graphql(&format!("read manifests of {slug}"), &query, variables)?;
        let mut found = Vec::new();
        for (i, path) in paths.iter().enumerate() {
            if let Some(text) = response
                .pointer(&format!("/data/repository/f{i}/text"))
                .and_then(|t| t.as_str())
            {
                found.push((path.clone(), text.to_string()));
            }
        }
        Ok(found)
    }
}
