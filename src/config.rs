use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use chrono::NaiveDate;
use chrono::format::{Item, StrftimeItems};
use globset::{Glob, GlobBuilder, GlobSet, GlobSetBuilder};
use serde::Deserialize;

use crate::consumer_bump::{RestoreMode, RestoreSettings};
use crate::model::{ChangedFile, Pr};

mod order;

pub use order::OrderConfig;

pub const DEFAULT_TRAIN_DATE_FORMAT: &str = "%d-%m-%Y";

pub fn render_date(format: &str, date: NaiveDate) -> Option<String> {
    let mut out = String::new();
    write!(out, "{}", date.format(format)).ok()?;
    Some(out)
}

pub fn validate_date_format(format: &str) -> Result<()> {
    if format.is_empty() {
        bail!("`train_date_format` is empty");
    }
    if StrftimeItems::new(format).any(|item| matches!(item, Item::Error)) {
        bail!("`train_date_format` is not a valid strftime format: `{format}`");
    }
    let first = NaiveDate::from_ymd_opt(2026, 10, 29).expect("constant date is valid");
    let second = NaiveDate::from_ymd_opt(2026, 10, 30).expect("constant date is valid");
    let (Some(a), Some(b)) = (render_date(format, first), render_date(format, second)) else {
        bail!(
            "`train_date_format` `{format}` cannot format a date (it uses a time or time zone field)"
        );
    };
    if a == b {
        bail!(
            "`train_date_format` `{format}` gives the same text for different days (`{a}`), so it needs a day field such as %d"
        );
    }
    Ok(())
}

pub fn validate_train_label(label: Option<&str>) -> Result<()> {
    if label.is_some_and(|l| l.trim().is_empty()) {
        bail!("`train_label` is empty");
    }
    Ok(())
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub orgs: Vec<String>,
    pub authors: Vec<String>,
    pub max_parallel: usize,
    pub train_prefix: String,
    pub train_date_format: String,
    pub train_label: Option<String>,
    pub ignore_branch_prefixes: Vec<String>,
    pub allow_missing_checks: bool,
    pub require_approval: bool,
    pub checks_optional_repos: Vec<String>,
    pub layer: Vec<LayerConfig>,
    pub order: Vec<OrderConfig>,
    pub deploy: DeployConfig,
    pub targets: BTreeMap<String, String>,
    pub packages: BTreeMap<String, String>,
    pub api: ApiConfig,
    pub merge: MergeConfig,
    pub bump: BumpConfig,
    pub log: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BumpConfig {
    pub restore_mode: Option<RestoreMode>,
    pub repos: BTreeMap<String, BumpRepoConfig>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BumpRepoConfig {
    pub restore_mode: Option<RestoreMode>,
    pub solution: Option<String>,
}

impl BumpConfig {
    pub fn settings_for(
        &self,
        repo: &str,
        mode: Option<RestoreMode>,
        solution: Option<&str>,
    ) -> RestoreSettings {
        let own = self
            .repos
            .iter()
            .find(|(slug, _)| slug.eq_ignore_ascii_case(repo))
            .map(|(_, config)| config);
        RestoreSettings {
            mode: mode
                .or(own.and_then(|config| config.restore_mode))
                .or(self.restore_mode)
                .unwrap_or_default(),
            solution: solution
                .map(str::to_string)
                .or_else(|| own.and_then(|config| config.solution.clone())),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MergeConfig {
    pub state_file: Option<PathBuf>,
    pub stale_pending_hours: u64,
    pub method: String,
    pub timeout_minutes: u64,
    pub poll_seconds: u64,
    pub poll_max_seconds: u64,
    pub package_poll_seconds: u64,
    pub package_wait_seconds: u64,
    pub package_max_behind: Option<u32>,
    pub no_run_grace_seconds: u64,
    pub no_deploy_repos: Vec<String>,
    pub repo_timeout_minutes: BTreeMap<String, u64>,
    pub same_target_settle_seconds: u64,
    pub repo_same_target_settle_seconds: BTreeMap<String, u64>,
    pub deploy_slots: BTreeMap<String, usize>,
    pub queued_timeout_minutes: u64,
    pub same_repo: SameRepo,
    pub one_by_one_repos: Vec<String>,
    pub bundle_test: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SameRepo {
    #[default]
    Bundle,
    OneByOne,
}

fn glob_matches(patterns: &[String], slug: &str) -> bool {
    patterns.iter().any(|pattern| {
        GlobBuilder::new(pattern)
            .case_insensitive(true)
            .build()
            .map(|g| g.compile_matcher().is_match(slug))
            .unwrap_or(false)
    })
}

impl Default for MergeConfig {
    fn default() -> Self {
        Self {
            state_file: None,
            stale_pending_hours: 24,
            method: "merge".to_string(),
            timeout_minutes: 30,
            poll_seconds: 15,
            poll_max_seconds: 60,
            package_poll_seconds: crate::feed::DEFAULT_INTERVAL,
            package_wait_seconds: crate::feed::DEFAULT_TIMEOUT,
            package_max_behind: None,
            no_run_grace_seconds: 120,
            no_deploy_repos: Vec::new(),
            repo_timeout_minutes: BTreeMap::new(),
            same_target_settle_seconds: 0,
            repo_same_target_settle_seconds: BTreeMap::new(),
            deploy_slots: BTreeMap::new(),
            queued_timeout_minutes: crate::deploy_wait::DEFAULT_QUEUED_TIMEOUT_MINUTES,
            same_repo: SameRepo::Bundle,
            one_by_one_repos: Vec::new(),
            bundle_test: BTreeMap::new(),
        }
    }
}

impl MergeConfig {
    pub fn bundles_repo(&self, slug: &str) -> bool {
        self.same_repo == SameRepo::Bundle && !glob_matches(&self.one_by_one_repos, slug)
    }

    pub fn bundle_test_for(&self, slug: &str) -> Option<&str> {
        self.bundle_test
            .iter()
            .find(|(repo, _)| repo.eq_ignore_ascii_case(slug))
            .map(|(_, command)| command.as_str())
    }

    pub fn same_target_settle(&self, slug: &str, base: &str) -> std::time::Duration {
        let exact = self
            .repo_same_target_settle_seconds
            .iter()
            .find(|(key, _)| {
                key.split_once('@')
                    .is_some_and(|(repo, branch)| repo.eq_ignore_ascii_case(slug) && branch == base)
            })
            .map(|(_, seconds)| *seconds);
        let repo = || {
            self.repo_same_target_settle_seconds
                .iter()
                .find(|(key, _)| !key.contains('@') && key.eq_ignore_ascii_case(slug))
                .map(|(_, seconds)| *seconds)
        };
        std::time::Duration::from_secs(
            exact
                .or_else(repo)
                .unwrap_or(self.same_target_settle_seconds),
        )
    }

    pub fn timeout_for(&self, slug: &str) -> std::time::Duration {
        let minutes = self
            .repo_timeout_minutes
            .iter()
            .find(|(repo, _)| repo.eq_ignore_ascii_case(slug))
            .map_or(self.timeout_minutes, |(_, minutes)| *minutes);
        std::time::Duration::from_secs(minutes.saturating_mul(60))
    }

    pub fn queued_ceiling(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.queued_timeout_minutes.saturating_mul(60))
    }

    pub fn waits_for_deploy(&self, slug: &str) -> bool {
        !self.no_deploy_repos.iter().any(|pattern| {
            GlobBuilder::new(pattern)
                .case_insensitive(true)
                .build()
                .map(|g| g.compile_matcher().is_match(slug))
                .unwrap_or(false)
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LayerConfig {
    pub name: String,
    pub repos: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DeployConfig {
    pub ddl_globs: Vec<String>,
    pub infra_repos: Vec<String>,
    pub infra_globs: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ApiConfig {
    pub max_requests: u32,
    pub max_per_minute: u32,
    pub min_remaining: u64,
    pub max_per_second: u32,
    pub reserve: Reserve,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Reserve {
    Percent(f64),
    Absolute(u64),
}

impl Reserve {
    pub fn floor(self, limit: u64) -> u64 {
        match self {
            Self::Percent(percent) => (limit as f64 * percent / 100.0).ceil() as u64,
            Self::Absolute(count) => count.min(limit),
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        match text.strip_suffix('%') {
            Some(percent) => percent
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|value| (0.0..=100.0).contains(value))
                .map(Self::Percent),
            None => text.parse::<u64>().ok().map(Self::Absolute),
        }
    }
}

impl std::fmt::Display for Reserve {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Percent(percent) => write!(f, "{percent}%"),
            Self::Absolute(count) => write!(f, "{count}"),
        }
    }
}

impl<'de> Deserialize<'de> for Reserve {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Count(u64),
            Text(String),
        }
        match Raw::deserialize(deserializer)? {
            Raw::Count(count) => Ok(Self::Absolute(count)),
            Raw::Text(text) => Self::parse(&text).ok_or_else(|| {
                serde::de::Error::custom(format!(
                    "api.reserve must be a count like 200 or a percentage like \"20%\", not {text:?}"
                ))
            }),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            orgs: Vec::new(),
            authors: Vec::new(),
            max_parallel: 4,
            train_prefix: "deploy/".to_string(),
            train_date_format: DEFAULT_TRAIN_DATE_FORMAT.to_string(),
            train_label: None,
            ignore_branch_prefixes: vec!["dependabot/".to_string(), "renovate/".to_string()],
            allow_missing_checks: false,
            require_approval: true,
            checks_optional_repos: Vec::new(),
            layer: Vec::new(),
            order: Vec::new(),
            deploy: DeployConfig::default(),
            targets: BTreeMap::new(),
            packages: BTreeMap::new(),
            api: ApiConfig::default(),
            merge: MergeConfig::default(),
            bump: BumpConfig::default(),
            log: false,
        }
    }
}

impl Default for DeployConfig {
    fn default() -> Self {
        Self {
            ddl_globs: vec![
                "**/*.sql".to_string(),
                "**/migrations/**".to_string(),
                "**/migration/**".to_string(),
            ],
            infra_repos: Vec::new(),
            infra_globs: vec!["**/*.tf".to_string()],
        }
    }
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            max_requests: 300,
            max_per_minute: 100,
            min_remaining: 200,
            max_per_second: 10,
            reserve: Reserve::Percent(20.0),
        }
    }
}

impl Config {
    pub fn blockers(&self, pr: &crate::model::Pr) -> Vec<String> {
        pr.blockers_with(
            self.allows_missing_checks(&pr.key.slug()),
            self.require_approval,
        )
    }

    pub fn allows_missing_checks(&self, slug: &str) -> bool {
        self.allow_missing_checks
            || self.checks_optional_repos.iter().any(|pattern| {
                GlobBuilder::new(pattern)
                    .case_insensitive(true)
                    .build()
                    .map(|g| g.compile_matcher().is_match(slug))
                    .unwrap_or(false)
            })
    }

    pub fn parse(text: &str) -> Result<Self> {
        crate::profile::ProfileSet::parse(text)?.into_single_config()
    }

    pub fn search_paths() -> Vec<PathBuf> {
        let mut paths = vec![PathBuf::from("pipetrain.toml")];
        if let Some(dir) = dirs::config_dir() {
            paths.push(dir.join("pipetrain").join("config.toml"));
        }
        paths
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum GateKind {
    Ddl,
    Infra,
}

pub struct Rules {
    layers: Vec<(String, GlobSet)>,
    order: Vec<Vec<GlobSet>>,
    ddl: GlobSet,
    infra_globs: GlobSet,
    infra_repos: HashSet<String>,
    targets: HashMap<String, String>,
    pub packages: HashMap<String, String>,
    pub evidence: crate::publishers::Evidence,
}

fn build_set(patterns: &[String], what: &str) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        let glob: Glob = GlobBuilder::new(pattern)
            .case_insensitive(true)
            .build()
            .with_context(|| format!("invalid glob `{pattern}` in {what}"))?;
        builder.add(glob);
    }
    builder
        .build()
        .with_context(|| format!("invalid globs in {what}"))
}

impl Rules {
    pub fn new(cfg: &Config) -> Result<Self> {
        let mut layers = Vec::new();
        for layer in &cfg.layer {
            if layer.name.trim().is_empty() {
                bail!("a [[layer]] has an empty name");
            }
            layers.push((
                layer.name.clone(),
                build_set(&layer.repos, &format!("layer `{}`", layer.name))?,
            ));
        }
        Ok(Self {
            layers,
            order: order::compile(&cfg.order)?,
            ddl: build_set(&cfg.deploy.ddl_globs, "deploy.ddl_globs")?,
            infra_globs: build_set(&cfg.deploy.infra_globs, "deploy.infra_globs")?,
            infra_repos: cfg
                .deploy
                .infra_repos
                .iter()
                .map(|r| r.to_lowercase())
                .collect(),
            targets: cfg
                .targets
                .iter()
                .map(|(k, v)| (k.to_lowercase(), v.clone()))
                .collect(),
            packages: cfg
                .packages
                .iter()
                .map(|(k, v)| (k.to_lowercase(), v.to_lowercase()))
                .collect(),
            evidence: crate::publishers::Evidence::default(),
        })
    }

    pub fn layer_of(&self, slug: &str) -> Option<(usize, &str)> {
        self.layers
            .iter()
            .enumerate()
            .find(|(_, (_, set))| set.is_match(slug))
            .map(|(rank, (name, _))| (rank, name.as_str()))
    }

    pub fn order_ranks(&self, slug: &str) -> Vec<Option<usize>> {
        order::ranks(&self.order, slug)
    }

    pub fn gate_of(&self, pr: &Pr) -> Option<(GateKind, String)> {
        if let Some(path) = first_match(&self.ddl, &pr.files) {
            return Some((GateKind::Ddl, path));
        }
        if self.infra_repos.contains(&pr.key.slug().to_lowercase()) {
            return Some((
                GateKind::Infra,
                "repo is listed in deploy.infra_repos".to_string(),
            ));
        }
        first_match(&self.infra_globs, &pr.files).map(|path| (GateKind::Infra, path))
    }

    pub fn target_of(&self, pr: &Pr) -> String {
        let slug = pr.key.slug();
        let group = self
            .targets
            .get(&slug.to_lowercase())
            .cloned()
            .unwrap_or(slug);
        format!("{}@{}", group, pr.base_ref)
    }
}

fn first_match(set: &GlobSet, files: &[ChangedFile]) -> Option<String> {
    files
        .iter()
        .find(|f| set.is_match(&f.path))
        .map(|f| f.path.clone())
}
