//! Bounded, fail-closed persistent automation policy loading.

use std::{
    collections::{HashMap, HashSet},
    fs::{File, Metadata},
    io::Read,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use rustix::fs::{Mode, OFlags};
use serde::{Deserialize, Serialize};
use splinterm_core::{DojoId, LairId, LayoutNode, SplintId, Topology};
use splinterm_protocol::{
    AutomationScope as OperationScope, NIXOS_MCP_PATH, SYSTEM_MCP_PATH, SYSTEM_MCP_SCOPES,
};

use crate::executable_identity::ExecutableIdentity;

const MAX_POLICY_BYTES: u64 = 256 * 1024;
const MAX_RULES: usize = 64;
const MAX_RESOURCES: usize = 64;
const MAX_RULE_ID_BYTES: usize = 64;
/// Every closed operation scope once, including `agent_status_report`.
const MAX_RULE_SCOPES: usize = 19;
const MAX_PATH_BYTES: usize = 4096;
const MAX_DIAGNOSTIC_BYTES: usize = 512;
const MAX_RESOLVED_RESOURCES_PER_RULE: usize = 512;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyDocument {
    schema: String,
    rules: Vec<PolicyRule>,
    #[serde(skip)]
    resolved_resources: HashMap<String, Vec<ResolvedResourceSelector>>,
}

impl PolicyDocument {
    fn deny_all() -> Self {
        Self {
            schema: "splinterm.policy.v2".into(),
            rules: Vec::new(),
            resolved_resources: HashMap::new(),
        }
    }

    /// An explicit opt-in for the system adapter. This is a template only.
    /// The ordinary secure policy loader and publication checks still apply.
    #[must_use]
    pub fn mcp_template(system_mcp: SystemMcp) -> Self {
        let mut document = Self::deny_all();
        document.rules.push(PolicyRule {
            id: "system-mcp-workspaces".into(),
            executable: ExecutableMatcher::SystemMcp { system_mcp },
            expires_at_unix_seconds: None,
            scopes: SYSTEM_MCP_SCOPES.to_vec(),
            resources: vec![
                ResourceSelector::Daemon {},
                ResourceSelector::AllWorkspaces {},
            ],
            limits: PolicyLimits {
                max_returned_rows: Some(80),
                max_results: Some(64),
                max_returned_bytes: Some(8 * 1024 * 1024),
                max_live_subscriptions: Some(4),
                max_spawn_count: Some(64),
                deadline_ms: Some(300_000),
            },
        });
        document
    }

    #[must_use]
    pub fn rule_count(&self) -> usize {
        self.rules.len()
    }

    /// Validated rules for the access inventory, including host-wide rules
    /// that remain visible between connections.
    #[must_use]
    pub fn rules(&self) -> &[PolicyRule] {
        &self.rules
    }

    #[must_use]
    pub fn authorize<'a>(
        &self,
        peer: impl Into<PolicyPeer<'a>>,
        request: &PolicyRequest<'_>,
        now_unix_seconds: u64,
    ) -> Option<PolicyMatch> {
        let peer = peer.into();
        self.rules.iter().find_map(|rule| {
            let resources = self.resolved_resources.get(&rule.id)?;
            rule.matches(peer, request, resources, now_unix_seconds)
                .then(|| PolicyMatch {
                    rule_id: rule.id.clone(),
                    from_system_mcp: matches!(rule.executable, ExecutableMatcher::SystemMcp { .. }),
                    max_spawn_count: rule.limits.max_spawn_count,
                    max_returned_bytes: rule.limits.max_returned_bytes,
                })
        })
    }

    fn status<'a>(
        &self,
        peer: impl Into<PolicyPeer<'a>>,
        resource: PolicyResource,
        now_unix_seconds: u64,
    ) -> Vec<splinterm_protocol::PersistentAuthorizationStatus> {
        let peer = peer.into();
        self.rules
            .iter()
            .filter(|rule| {
                rule.executable.matches(peer)
                    && rule
                        .expires_at_unix_seconds
                        .is_none_or(|expiration| expiration > now_unix_seconds)
                    && self
                        .resolved_resources
                        .get(&rule.id)
                        .is_some_and(|resources| {
                            resources.iter().any(|selector| selector.matches(resource))
                        })
            })
            .map(|rule| splinterm_protocol::PersistentAuthorizationStatus {
                policy_rule_id: rule.id.clone(),
                scopes: rule.scopes.clone(),
                expires_at_unix_seconds: rule.expires_at_unix_seconds,
            })
            .collect()
    }

    fn resolve_against(&mut self, topology: &Topology) -> Result<()> {
        let mut resolved = HashMap::with_capacity(self.rules.len());
        for rule in &self.rules {
            let mut resources = HashSet::new();
            for selector in &rule.resources {
                match selector {
                    ResourceSelector::Daemon {} => {
                        insert_resolved(&mut resources, ResolvedResourceSelector::Daemon)?;
                    }
                    ResourceSelector::AllWorkspaces {} => {
                        insert_resolved(&mut resources, ResolvedResourceSelector::AllWorkspaces)?;
                    }
                    ResourceSelector::Lair { lair_id } => {
                        let lair = topology.find_lair(*lair_id).context(
                            "policy Lair selector is not present in the topology snapshot",
                        )?;
                        insert_resolved(&mut resources, ResolvedResourceSelector::Lair(lair.id))?;
                        for dojo in &lair.dojos {
                            insert_resolved(
                                &mut resources,
                                ResolvedResourceSelector::Dojo(dojo.id),
                            )?;
                            resolve_layout(&dojo.root, &mut resources)?;
                        }
                    }
                    ResourceSelector::Dojo { dojo_id } => {
                        let dojo = topology.find_dojo(*dojo_id).context(
                            "policy Dojo selector is not present in the topology snapshot",
                        )?;
                        insert_resolved(&mut resources, ResolvedResourceSelector::Dojo(dojo.id))?;
                        resolve_layout(&dojo.root, &mut resources)?;
                    }
                    ResourceSelector::Splint {
                        splint_id,
                        incarnation,
                    } => {
                        topology.find_splint(*splint_id).context(
                            "policy Splint selector is not present in the topology snapshot",
                        )?;
                        insert_resolved(
                            &mut resources,
                            ResolvedResourceSelector::Splint {
                                splint_id: *splint_id,
                                incarnation: incarnation.clone(),
                            },
                        )?;
                    }
                }
            }
            resolved.insert(rule.id.clone(), resources.into_iter().collect());
        }
        self.resolved_resources = resolved;
        Ok(())
    }
}

fn resolve_layout(
    node: &LayoutNode,
    resources: &mut HashSet<ResolvedResourceSelector>,
) -> Result<()> {
    match node {
        LayoutNode::Leaf(splint) => insert_resolved(
            resources,
            ResolvedResourceSelector::Splint {
                splint_id: splint.id,
                incarnation: IncarnationSelector::Current("current".into()),
            },
        ),
        LayoutNode::Branch { first, second, .. } => {
            resolve_layout(first, resources)?;
            resolve_layout(second, resources)
        }
    }
}

fn insert_resolved(
    resources: &mut HashSet<ResolvedResourceSelector>,
    resource: ResolvedResourceSelector,
) -> Result<()> {
    resources.insert(resource);
    if resources.len() > MAX_RESOLVED_RESOURCES_PER_RULE {
        bail!("policy rule expands beyond {MAX_RESOLVED_RESOURCES_PER_RULE} snapshot resources");
    }
    Ok(())
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyRule {
    pub id: String,
    pub executable: ExecutableMatcher,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_unix_seconds: Option<u64>,
    pub scopes: Vec<OperationScope>,
    pub resources: Vec<ResourceSelector>,
    pub limits: PolicyLimits,
}

/// Only the two system installations can follow an MCP package upgrade.
/// The spelling is part of the contract. A user profile is never a substitute.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(try_from = "String", into = "&'static str")]
pub enum SystemMcp {
    System,
    NixOs,
}

impl TryFrom<String> for SystemMcp {
    type Error = &'static str;

    fn try_from(path: String) -> Result<Self, Self::Error> {
        match path.as_str() {
            SYSTEM_MCP_PATH => Ok(Self::System),
            NIXOS_MCP_PATH => Ok(Self::NixOs),
            _ => Err("expected the system MCP adapter path"),
        }
    }
}

impl From<SystemMcp> for &'static str {
    fn from(installation: SystemMcp) -> Self {
        match installation {
            SystemMcp::System => SYSTEM_MCP_PATH,
            SystemMcp::NixOs => NIXOS_MCP_PATH,
        }
    }
}

impl SystemMcp {
    #[must_use]
    pub fn path(self) -> &'static Path {
        Path::new(<&str>::from(self))
    }
}

/// Evidence from one pidfd-pinned connection. The daemon sets `system_mcp`
/// only after the protected path walk matched the executing device and inode.
#[derive(Clone, Copy, Debug)]
pub struct PolicyPeer<'a> {
    pub executable: &'a ExecutableIdentity,
    pub system_mcp: Option<SystemMcp>,
}

impl<'a> From<&'a ExecutableIdentity> for PolicyPeer<'a> {
    fn from(executable: &'a ExecutableIdentity) -> Self {
        Self {
            executable,
            system_mcp: None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum ExecutableMatcher {
    Exact { path: PathBuf, sha256: String },
    SystemMcp { system_mcp: SystemMcp },
}

impl ExecutableMatcher {
    #[must_use]
    pub fn path(&self) -> &Path {
        match self {
            Self::Exact { path, .. } => path,
            Self::SystemMcp { system_mcp } => system_mcp.path(),
        }
    }

    #[must_use]
    pub fn matches(&self, peer: PolicyPeer<'_>) -> bool {
        match self {
            Self::Exact { path, sha256 } => {
                *path == peer.executable.path && *sha256 == peer.executable.sha256
            }
            Self::SystemMcp { system_mcp } => peer.system_mcp == Some(*system_mcp),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ResourceSelector {
    // Empty struct variants make serde reject stray fields on these tagged
    // selectors. A unit variant silently discards an apparent restriction.
    Daemon {},
    /// Every current and future workspace and its descendants. Excludes the daemon.
    AllWorkspaces {},
    Lair {
        lair_id: LairId,
    },
    Dojo {
        dojo_id: DojoId,
    },
    Splint {
        splint_id: SplintId,
        incarnation: IncarnationSelector,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(untagged)]
pub enum IncarnationSelector {
    Exact(u64),
    Current(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum ResolvedResourceSelector {
    Daemon,
    AllWorkspaces,
    Lair(LairId),
    Dojo(DojoId),
    Splint {
        splint_id: SplintId,
        incarnation: IncarnationSelector,
    },
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct PolicyLimits {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_returned_rows: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_results: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_returned_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_live_subscriptions: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_spawn_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RequestedLimits {
    pub returned_rows: Option<usize>,
    pub results: Option<usize>,
    pub returned_bytes: Option<usize>,
    pub live_subscriptions: Option<usize>,
    pub spawn_count: Option<usize>,
    pub deadline_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyResource {
    Daemon,
    Lair {
        lair_id: LairId,
    },
    Dojo {
        lair_id: LairId,
        dojo_id: DojoId,
    },
    Splint {
        lair_id: LairId,
        dojo_id: DojoId,
        splint_id: SplintId,
        incarnation: Option<u64>,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct PolicyRequest<'a> {
    pub required_scopes: &'a [OperationScope],
    pub any_scope: &'a [OperationScope],
    pub resources: &'a [PolicyResource],
    pub limits: RequestedLimits,
}

#[derive(Clone, Debug)]
pub struct PolicyMatch {
    pub rule_id: String,
    /// A system rule cannot be exchanged for a separate process grant.
    pub from_system_mcp: bool,
    max_spawn_count: Option<usize>,
    pub max_returned_bytes: Option<usize>,
}

impl PolicyRule {
    fn matches(
        &self,
        peer: PolicyPeer<'_>,
        request: &PolicyRequest<'_>,
        resolved_resources: &[ResolvedResourceSelector],
        now_unix_seconds: u64,
    ) -> bool {
        self.executable.matches(peer)
            && self
                .expires_at_unix_seconds
                .is_none_or(|expiration| expiration > now_unix_seconds)
            && !request.resources.is_empty()
            && request
                .required_scopes
                .iter()
                .all(|scope| self.scopes.contains(scope))
            && (request.any_scope.is_empty()
                || request
                    .any_scope
                    .iter()
                    .any(|scope| self.scopes.contains(scope)))
            && request.resources.iter().all(|resource| {
                resolved_resources
                    .iter()
                    .any(|selector| selector.matches(*resource))
            })
            && self.limits.allows(request.limits)
    }
}

impl ResolvedResourceSelector {
    fn matches(&self, resource: PolicyResource) -> bool {
        match (self, resource) {
            (Self::Daemon, PolicyResource::Daemon)
            | (
                Self::AllWorkspaces,
                PolicyResource::Lair { .. }
                | PolicyResource::Dojo { .. }
                | PolicyResource::Splint { .. },
            ) => true,
            (Self::Lair(expected), PolicyResource::Lair { lair_id }) => *expected == lair_id,
            (Self::Dojo(expected), PolicyResource::Dojo { dojo_id, .. }) => *expected == dojo_id,
            (
                Self::Splint {
                    splint_id,
                    incarnation,
                },
                PolicyResource::Splint {
                    splint_id: requested_id,
                    incarnation: requested_incarnation,
                    ..
                },
            ) => {
                *splint_id == requested_id
                    && match incarnation {
                        IncarnationSelector::Exact(expected) => {
                            Some(*expected) == requested_incarnation
                        }
                        IncarnationSelector::Current(value) => value == "current",
                    }
            }
            _ => false,
        }
    }
}

impl PolicyLimits {
    fn populated_fields(&self) -> usize {
        [
            self.max_returned_rows.is_some(),
            self.max_results.is_some(),
            self.max_returned_bytes.is_some(),
            self.max_live_subscriptions.is_some(),
            self.max_spawn_count.is_some(),
            self.deadline_ms.is_some(),
        ]
        .into_iter()
        .filter(|present| *present)
        .count()
    }

    fn allows(&self, requested: RequestedLimits) -> bool {
        limit_allows(self.max_returned_rows, requested.returned_rows)
            && limit_allows(self.max_results, requested.results)
            && limit_allows(self.max_returned_bytes, requested.returned_bytes)
            && limit_allows(self.max_live_subscriptions, requested.live_subscriptions)
            && limit_allows(self.max_spawn_count, requested.spawn_count)
            && limit_allows(self.deadline_ms, requested.deadline_ms)
    }

    fn validate(&self) -> Result<()> {
        if self.populated_fields() == 0 {
            bail!("policy limits must contain at least one bound");
        }
        bounded(self.max_returned_rows, 80, "max_returned_rows")?;
        bounded(self.max_results, 64, "max_results")?;
        bounded(
            self.max_returned_bytes,
            8 * 1024 * 1024,
            "max_returned_bytes",
        )?;
        bounded(self.max_live_subscriptions, 4, "max_live_subscriptions")?;
        bounded(self.max_spawn_count, 64, "max_spawn_count")?;
        if self
            .deadline_ms
            .is_some_and(|value| value == 0 || value > 300_000)
        {
            bail!("deadline_ms is outside policy bounds");
        }
        Ok(())
    }
}

fn limit_allows<T: PartialOrd>(allowed: Option<T>, requested: Option<T>) -> bool {
    requested.is_none_or(|requested| allowed.is_some_and(|allowed| requested <= allowed))
}

fn bounded(value: Option<usize>, maximum: usize, name: &str) -> Result<()> {
    if value.is_some_and(|value| value == 0 || value > maximum) {
        bail!("{name} is outside policy bounds");
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct PolicyGeneration {
    pub id: u64,
    pub document: Arc<PolicyDocument>,
    pub diagnostic: Option<String>,
}

#[derive(Debug)]
pub struct PolicyStore {
    generation: PolicyGeneration,
    spawn_counts: HashMap<String, usize>,
}

impl Default for PolicyStore {
    fn default() -> Self {
        Self {
            generation: PolicyGeneration {
                id: 1,
                document: Arc::new(PolicyDocument::deny_all()),
                diagnostic: None,
            },
            spawn_counts: HashMap::new(),
        }
    }
}

impl PolicyStore {
    #[must_use]
    pub fn snapshot(&self) -> PolicyGeneration {
        self.generation.clone()
    }

    pub fn authorize<'a>(
        &mut self,
        peer: impl Into<PolicyPeer<'a>>,
        request: &PolicyRequest<'_>,
        now_unix_seconds: u64,
    ) -> Option<PolicyMatch> {
        let matched = self
            .generation
            .document
            .authorize(peer, request, now_unix_seconds)?;
        if let Some(requested) = request.limits.spawn_count {
            let allowed = matched.max_spawn_count?;
            let used = self
                .spawn_counts
                .entry(matched.rule_id.clone())
                .or_default();
            let next = used.checked_add(requested)?;
            if next > allowed {
                return None;
            }
            *used = next;
        }
        Some(matched)
    }

    #[must_use]
    pub fn status<'a>(
        &self,
        peer: impl Into<PolicyPeer<'a>>,
        resource: PolicyResource,
        now_unix_seconds: u64,
    ) -> Vec<splinterm_protocol::PersistentAuthorizationStatus> {
        self.generation
            .document
            .status(peer, resource, now_unix_seconds)
    }

    pub fn reload(&mut self, path: Option<&Path>, lair: &Topology) -> PolicyGeneration {
        self.publish(prepare(path.map(Path::to_path_buf)), lair)
    }

    pub fn publish(&mut self, mut candidate: PolicyCandidate, lair: &Topology) -> PolicyGeneration {
        if candidate.diagnostic.is_none()
            && let Err(error) = candidate.document.resolve_against(lair)
        {
            candidate.document = PolicyDocument::deny_all();
            candidate.diagnostic = Some(bounded_diagnostic(&error.to_string()));
        }
        let next_id = self.generation.id.saturating_add(1).max(1);
        self.generation = PolicyGeneration {
            id: next_id,
            document: Arc::new(candidate.document),
            diagnostic: candidate.diagnostic,
        };
        self.spawn_counts.clear();
        self.snapshot()
    }
}

pub struct PolicyCandidate {
    document: PolicyDocument,
    diagnostic: Option<String>,
}

impl PolicyCandidate {
    /// A deny-all candidate for a reload that could not produce a policy.
    #[must_use]
    pub fn rejected(diagnostic: &str) -> Self {
        Self {
            document: PolicyDocument::deny_all(),
            diagnostic: Some(bounded_diagnostic(diagnostic)),
        }
    }
}

#[must_use]
pub fn prepare(path: Option<PathBuf>) -> PolicyCandidate {
    let (document, diagnostic) = match path {
        None => (PolicyDocument::deny_all(), None),
        Some(path) => match inspect_file(&path) {
            Ok(document) => (document, None),
            Err(error) => (
                PolicyDocument::deny_all(),
                Some(bounded_diagnostic(&error.to_string())),
            ),
        },
    };
    PolicyCandidate {
        document,
        diagnostic,
    }
}

pub fn configured_path() -> Option<PathBuf> {
    std::env::var_os("SPLINTERM_POLICY").map(PathBuf::from)
}

/// Loads and semantically validates one policy without publishing it.
///
/// This uses the same bounded, owner-checked, no-symlink path as daemon startup
/// and reload, making it suitable for local administrative validation.
/// # Errors
///
/// Returns an error when the path, file metadata, bounded JSON, or semantic
/// policy constraints fail validation.
pub fn inspect_file(path: &Path) -> Result<PolicyDocument> {
    validate_policy_path(path)?;
    let file = open_without_symlinks(path)?;
    let metadata = file.metadata().context("cannot stat opened policy")?;
    validate_policy_metadata(&metadata)?;
    let bytes = read_bounded(file, metadata.len())?;
    let document: PolicyDocument =
        serde_json::from_slice(&bytes).context("policy is not valid bounded JSON")?;
    validate_document(&document)?;
    Ok(document)
}

fn validate_policy_path(path: &Path) -> Result<()> {
    let bytes = path.as_os_str().as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_PATH_BYTES || !path.is_absolute() {
        bail!("policy path must be a bounded absolute path");
    }
    if path
        .components()
        .any(|component| !matches!(component, Component::RootDir | Component::Normal(_)))
    {
        bail!("policy path must be canonical");
    }
    Ok(())
}

#[allow(
    clippy::unnecessary_debug_formatting,
    reason = "Debug formatting escapes untrusted policy path components"
)]
fn open_without_symlinks(path: &Path) -> Result<File> {
    let components = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(component) => Some(component),
            _ => None,
        })
        .collect::<Vec<_>>();
    let (file_name, directories) = components
        .split_last()
        .context("policy path does not name a file")?;
    let mut directory = rustix::fs::open(
        "/",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .context("cannot open policy root")?;
    for component in directories {
        directory = rustix::fs::openat(
            &directory,
            *component,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .with_context(|| format!("cannot open policy directory component {component:?}"))?;
    }
    // Inspect the opened descriptor before reading it. A FIFO must not block
    // this open indefinitely before the regular-file validation can reject it.
    let descriptor = rustix::fs::openat(
        &directory,
        *file_name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .context("cannot open policy file")?;
    Ok(File::from(descriptor))
}

fn validate_policy_metadata(metadata: &Metadata) -> Result<()> {
    if !metadata.is_file() || metadata.nlink() != 1 {
        bail!("policy must be a regular file with one hard link");
    }
    if metadata.len() == 0 || metadata.len() > MAX_POLICY_BYTES {
        bail!("policy size is outside 1..={MAX_POLICY_BYTES} bytes");
    }
    let owner = metadata.uid();
    let daemon_uid = rustix::process::geteuid().as_raw();
    let mode = metadata.mode() & 0o777;
    if owner == daemon_uid {
        if mode != 0o600 {
            bail!("daemon-owned policy mode must be 0600");
        }
    } else if owner != 0 || mode & 0o022 != 0 {
        bail!("policy owner or write permissions are unsafe");
    }
    Ok(())
}

fn read_bounded(mut file: File, expected_size: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(usize::try_from(expected_size).unwrap_or(0));
    file.by_ref()
        .take(MAX_POLICY_BYTES + 1)
        .read_to_end(&mut bytes)
        .context("cannot read policy")?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) != expected_size {
        bail!("policy changed while reading");
    }
    Ok(bytes)
}

fn validate_document(document: &PolicyDocument) -> Result<()> {
    if document.schema != "splinterm.policy.v2" {
        bail!("unsupported policy schema");
    }
    if document.rules.len() > MAX_RULES {
        bail!("policy contains too many rules");
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut ids = HashSet::with_capacity(document.rules.len());
    for rule in &document.rules {
        validate_rule(rule, now)?;
        if !ids.insert(&rule.id) {
            bail!("policy rule IDs must be unique");
        }
    }
    Ok(())
}

fn validate_rule(rule: &PolicyRule, now: u64) -> Result<()> {
    let id = rule.id.as_bytes();
    if id.is_empty()
        || id.len() > MAX_RULE_ID_BYTES
        || !id[0].is_ascii_lowercase()
        || !id
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
    {
        bail!("policy rule ID is invalid");
    }
    match &rule.executable {
        ExecutableMatcher::Exact { path, sha256 } => {
            validate_policy_path(path).context("invalid executable policy path")?;
            if sha256.len() != 64
                || !sha256
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            {
                bail!("policy executable SHA-256 is invalid");
            }
            if rule.resources.contains(&ResourceSelector::AllWorkspaces {}) {
                bail!("all_workspaces requires a system_mcp identity");
            }
        }
        ExecutableMatcher::SystemMcp { .. } => {
            if !rule.resources.contains(&ResourceSelector::AllWorkspaces {})
                || rule.resources.iter().any(|r| {
                    !matches!(
                        r,
                        ResourceSelector::AllWorkspaces {} | ResourceSelector::Daemon {}
                    )
                })
            {
                bail!("system_mcp requires all_workspaces and optionally daemon");
            }
            if rule
                .scopes
                .iter()
                .any(|scope| !SYSTEM_MCP_SCOPES.contains(scope))
            {
                bail!("administrative scopes require an exact executable digest");
            }
        }
    }
    if rule
        .expires_at_unix_seconds
        .is_some_and(|expiration| expiration <= now)
    {
        bail!("policy contains an expired rule");
    }
    if rule.scopes.is_empty() || rule.scopes.len() > MAX_RULE_SCOPES {
        bail!("policy rule scopes are empty or exceed limits");
    }
    if rule.scopes.iter().collect::<HashSet<_>>().len() != rule.scopes.len() {
        bail!("policy rule scopes must be unique");
    }
    if rule.resources.is_empty() || rule.resources.len() > MAX_RESOURCES {
        bail!("policy rule resources are empty or exceed limits");
    }
    if rule.resources.iter().collect::<HashSet<_>>().len() != rule.resources.len() {
        bail!("policy rule resources must be unique");
    }
    for resource in &rule.resources {
        if let ResourceSelector::Splint { incarnation, .. } = resource {
            match incarnation {
                IncarnationSelector::Exact(value) if *value == 0 => {
                    bail!("policy Splint incarnation must be nonzero");
                }
                IncarnationSelector::Current(value) if value != "current" => {
                    bail!("policy current incarnation selector is invalid");
                }
                _ => {}
            }
        }
    }
    rule.limits.validate()
}

fn bounded_diagnostic(message: &str) -> String {
    message.chars().take(MAX_DIAGNOSTIC_BYTES).collect()
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt};

    use super::*;

    fn test_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "splinterm-policy-{}-{name}.json",
            std::process::id()
        ))
    }

    fn valid_policy() -> String {
        format!(
            r#"{{
              "schema":"splinterm.policy.v2",
              "rules":[{{
                "id":"reader",
                "executable":{{"path":"/usr/bin/client","sha256":"{}"}},
                "scopes":["terminal_visible_read"],
                "resources":[{{"kind":"splint","splint_id":"{}","incarnation":"current"}}],
                "limits":{{"max_returned_rows":40}}
              }}]
            }}"#,
            "a".repeat(64),
            SplintId::new()
        )
    }

    fn write_policy(path: &Path, contents: &str, mode: u32) {
        fs::write(path, contents).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn topology_with_splint(splint_id: SplintId) -> (Topology, LairId, DojoId) {
        let mut dojo = splinterm_core::Lair::new("policy", PathBuf::from("/tmp"));
        let dojo_id = dojo.dojos[0].id;
        let LayoutNode::Leaf(splint) = &mut dojo.dojos[0].root else {
            unreachable!("new Lair starts with one leaf");
        };
        splint.id = splint_id;
        dojo.dojos[0].default_focus = splint_id;
        let lair_id = dojo.id;
        let mut lair = Topology::new();
        lair.insert_lair_at(lair.revision(), dojo).unwrap();
        (lair, lair_id, dojo_id)
    }

    #[test]
    fn system_mcp_requires_explicit_closed_identity_resources_and_scopes() {
        let path = test_path("mcp-policy");
        let mut doc =
            serde_json::to_value(PolicyDocument::mcp_template(SystemMcp::System)).unwrap();
        write_policy(&path, &doc.to_string(), 0o600);
        assert_eq!(
            serde_json::to_value(inspect_file(&path).unwrap()).unwrap(),
            doc
        );
        for (key, value) in [
            (
                "resources",
                serde_json::json!([{"kind":"all_workspaces"},{"kind":"daemon","lair_id":LairId::new()}]),
            ),
            (
                "executable",
                serde_json::json!({"system_mcp":"/tmp/splinterm-mcp"}),
            ),
            (
                "executable",
                serde_json::json!({"system_mcp":{"/usr/bin/splinterm-mcp":null}}),
            ),
            ("executable", serde_json::json!(["/usr/bin/splinterm-mcp"])),
            (
                "executable",
                serde_json::json!({"system_mcp":"/home/u/.nix-profile/bin/splinterm-mcp"}),
            ),
            (
                "executable",
                serde_json::json!({"system_mcp":"/usr/bin/splinterm-mcp", "sha256":"a".repeat(64)}),
            ),
            (
                "executable",
                serde_json::json!({"path":"/usr/bin/splinterm-mcp","sha256":"b".repeat(64)}),
            ),
            ("resources", serde_json::json!([{"kind":"daemon"}])),
            (
                "resources",
                serde_json::json!([{"kind":"all_workspaces","lair_id":LairId::new()}]),
            ),
            (
                "resources",
                serde_json::json!([{"kind":"all_workspaces"},{"kind":"lair","lair_id":LairId::new()}]),
            ),
            ("scopes", serde_json::json!(["authorization_inspect"])),
            ("scopes", serde_json::json!(["authorization_revoke"])),
            ("scopes", serde_json::json!(["audit_inspect"])),
        ] {
            let original = doc["rules"][0][key].take();
            doc["rules"][0][key] = value;
            write_policy(&path, &doc.to_string(), 0o600);
            assert!(inspect_file(&path).is_err(), "accepted {doc}");
            doc["rules"][0][key] = original;
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn system_mcp_follows_new_resources_but_keeps_expiry_limits_and_daemon_separate() {
        let path = test_path("mcp-scope");
        let mut document = PolicyDocument::mcp_template(SystemMcp::NixOs);
        let rule = &mut document.rules[0];
        rule.resources = vec![ResourceSelector::AllWorkspaces {}];
        rule.limits.max_spawn_count = Some(1);
        rule.expires_at_unix_seconds = Some(u64::MAX);
        write_policy(&path, &serde_json::to_string(&document).unwrap(), 0o600);
        let mut store = PolicyStore::default();
        assert!(
            store
                .reload(Some(&path), &Topology::new())
                .diagnostic
                .is_none()
        );
        fs::remove_file(path).unwrap();
        let executable = ExecutableIdentity {
            path: PathBuf::from("/nix/store/adapter/bin/splinterm-mcp"),
            device: 1,
            inode: 2,
            owner_uid: 0,
            mode: 0o555,
            size: 1,
            sha256: "a".repeat(64),
        };
        let peer = PolicyPeer {
            executable: &executable,
            system_mcp: Some(SystemMcp::NixOs),
        };
        let lair_id = LairId::new();
        let dojo_id = DojoId::new();
        let pane = PolicyResource::Splint {
            lair_id,
            dojo_id,
            splint_id: SplintId::new(),
            incarnation: Some(12),
        };
        let request = PolicyRequest {
            required_scopes: &[OperationScope::Input, OperationScope::Resize],
            any_scope: &[],
            resources: &[
                PolicyResource::Lair { lair_id },
                PolicyResource::Dojo { lair_id, dojo_id },
                pane,
            ],
            limits: RequestedLimits::default(),
        };
        assert!(store.authorize(peer, &request, 0).is_some());
        assert!(store.authorize(&executable, &request, 0).is_none());
        let other = PolicyPeer {
            system_mcp: Some(SystemMcp::System),
            ..peer
        };
        assert!(store.authorize(other, &request, 0).is_none());
        assert!(store.authorize(peer, &request, u64::MAX).is_none());
        assert!(store.status(other, pane, 0).is_empty());
        assert_eq!(store.status(peer, pane, 0).len(), 1);
        let daemon = PolicyRequest {
            resources: &[PolicyResource::Daemon],
            ..request
        };
        assert!(store.authorize(peer, &daemon, 0).is_none());
        let admin = PolicyRequest {
            required_scopes: &[OperationScope::AuditInspect],
            ..request
        };
        assert!(store.authorize(peer, &admin, 0).is_none());
        let spawn = PolicyRequest {
            required_scopes: &[OperationScope::ProcessSpawn],
            limits: RequestedLimits {
                spawn_count: Some(1),
                ..RequestedLimits::default()
            },
            ..request
        };
        assert!(store.authorize(peer, &spawn, 0).is_some());
        assert!(store.authorize(peer, &spawn, 0).is_none());
        store.reload(None, &Topology::new());
        assert!(store.authorize(peer, &request, 0).is_none());
    }

    #[test]
    fn loads_owner_only_policy_through_no_symlink_path_walk() {
        let path = test_path("valid");
        write_policy(&path, &valid_policy(), 0o600);

        let document = inspect_file(&path).unwrap();

        assert_eq!(document.rules.len(), 1);
        assert_eq!(document.rules[0].id, "reader");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn fifo_policy_is_rejected_without_waiting_for_a_writer() {
        const CHILD_PATH: &str = "SPLINTERM_POLICY_FIFO_TEST_PATH";
        if let Some(path) = std::env::var_os(CHILD_PATH) {
            let error = inspect_file(Path::new(&path)).unwrap_err();
            assert!(error.to_string().contains("regular file"));
            return;
        }

        let path = test_path("fifo");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &path,
            rustix::fs::FileType::Fifo,
            Mode::RUSR | Mode::WUSR,
            0,
        )
        .unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "policy::tests::fifo_policy_is_rejected_without_waiting_for_a_writer",
                "--nocapture",
            ])
            .env(CHILD_PATH, &path)
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if std::time::Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                break None;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        fs::remove_file(path).unwrap();
        assert!(
            status.is_some_and(|status| status.success()),
            "policy loader blocked or failed"
        );
    }

    #[test]
    fn reload_failure_atomically_installs_deny_all_generation() {
        let path = test_path("reload");
        write_policy(&path, &valid_policy(), 0o600);
        let document = inspect_file(&path).unwrap();
        let ResourceSelector::Splint { splint_id, .. } = document.rules[0].resources[0] else {
            panic!("expected Splint selector");
        };
        let (lair, _, _) = topology_with_splint(splint_id);
        let mut store = PolicyStore::default();
        let loaded = store.reload(Some(&path), &lair);
        assert_eq!(loaded.document.rules.len(), 1);
        assert!(loaded.diagnostic.is_none());

        write_policy(&path, "{\"schema\":\"wrong\",\"rules\":[]}", 0o600);
        let denied = store.reload(Some(&path), &lair);

        assert!(denied.id > loaded.id);
        assert!(denied.document.rules.is_empty());
        assert!(denied.diagnostic.is_some());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn rejected_candidate_replaces_a_loaded_policy_with_deny_all() {
        let path = test_path("rejected-candidate");
        write_policy(&path, &valid_policy(), 0o600);
        let document = inspect_file(&path).unwrap();
        let ResourceSelector::Splint { splint_id, .. } = document.rules[0].resources[0] else {
            panic!("expected Splint selector");
        };
        let (lair, _, _) = topology_with_splint(splint_id);
        let mut store = PolicyStore::default();
        let loaded = store.reload(Some(&path), &lair);
        assert_eq!(loaded.document.rules.len(), 1);

        let denied = store.publish(PolicyCandidate::rejected("reload crashed"), &lair);

        assert!(denied.id > loaded.id);
        assert!(denied.document.rules.is_empty());
        assert_eq!(denied.diagnostic.as_deref(), Some("reload crashed"));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn exact_identity_scope_resource_and_limit_match_is_narrow() {
        let path = test_path("match");
        write_policy(&path, &valid_policy(), 0o600);
        let mut document = inspect_file(&path).unwrap();
        let rule = &document.rules[0];
        let ResourceSelector::Splint { splint_id, .. } = rule.resources[0] else {
            panic!("expected Splint selector");
        };
        let (lair, lair_id, dojo_id) = topology_with_splint(splint_id);
        document.resolve_against(&lair).unwrap();
        let executable = ExecutableIdentity {
            path: PathBuf::from("/usr/bin/client"),
            device: 1,
            inode: 2,
            owner_uid: 0,
            mode: 0o755,
            size: 1,
            sha256: "a".repeat(64),
        };
        let resource = PolicyResource::Splint {
            lair_id,
            dojo_id,
            splint_id,
            incarnation: Some(9),
        };
        let request = PolicyRequest {
            required_scopes: &[OperationScope::TerminalVisibleRead],
            any_scope: &[],
            resources: &[resource],
            limits: RequestedLimits {
                returned_rows: Some(40),
                ..RequestedLimits::default()
            },
        };

        let matched = document.authorize(&executable, &request, u64::MAX / 2);
        assert_eq!(matched.unwrap().rule_id, "reader");
        let status = document.status(&executable, resource, u64::MAX / 2);
        assert_eq!(status.len(), 1);
        assert_eq!(status[0].policy_rule_id, "reader");
        assert_eq!(status[0].scopes, vec![OperationScope::TerminalVisibleRead]);
        assert_eq!(status[0].expires_at_unix_seconds, None);

        let excessive = PolicyRequest {
            limits: RequestedLimits {
                returned_rows: Some(41),
                ..RequestedLimits::default()
            },
            ..request
        };
        assert!(
            document
                .authorize(&executable, &excessive, u64::MAX / 2)
                .is_none()
        );
        let wrong_scope = PolicyRequest {
            required_scopes: &[OperationScope::Input],
            ..request
        };
        assert!(
            document
                .authorize(&executable, &wrong_scope, u64::MAX / 2)
                .is_none()
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn agent_status_report_scope_parses_and_matches_only_its_splint() {
        let path = test_path("agent-status");
        let splint_id = SplintId::new();
        let policy = format!(
            r#"{{"schema":"splinterm.policy.v2","rules":[{{
                "id":"status-reporter",
                "executable":{{"path":"/usr/bin/client","sha256":"{}"}},
                "scopes":["agent_status_report"],
                "resources":[{{"kind":"splint","splint_id":"{splint_id}","incarnation":"current"}}],
                "limits":{{"max_results":1}}
            }}]}}"#,
            "a".repeat(64)
        );
        write_policy(&path, &policy, 0o600);
        let mut document = inspect_file(&path).unwrap();
        let (lair, lair_id, dojo_id) = topology_with_splint(splint_id);
        document.resolve_against(&lair).unwrap();
        let executable = ExecutableIdentity {
            path: PathBuf::from("/usr/bin/client"),
            device: 1,
            inode: 2,
            owner_uid: 0,
            mode: 0o755,
            size: 1,
            sha256: "a".repeat(64),
        };
        let resource = PolicyResource::Splint {
            lair_id,
            dojo_id,
            splint_id,
            incarnation: Some(4),
        };
        let matched = document.authorize(
            &executable,
            &PolicyRequest {
                required_scopes: &[OperationScope::AgentStatusReport],
                any_scope: &[],
                resources: &[resource],
                limits: RequestedLimits::default(),
            },
            u64::MAX / 2,
        );
        assert_eq!(matched.unwrap().rule_id, "status-reporter");
        let other = PolicyResource::Splint {
            lair_id,
            dojo_id,
            splint_id: SplintId::new(),
            incarnation: Some(4),
        };
        assert!(
            document
                .authorize(
                    &executable,
                    &PolicyRequest {
                        required_scopes: &[OperationScope::AgentStatusReport],
                        any_scope: &[],
                        resources: &[other],
                        limits: RequestedLimits::default(),
                    },
                    u64::MAX / 2,
                )
                .is_none()
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn spawn_limit_is_consumed_atomically_within_generation() {
        let path = test_path("spawn-limit");
        let policy = format!(
            r#"{{"schema":"splinterm.policy.v2","rules":[{{
                "id":"spawner",
                "executable":{{"path":"/usr/bin/client","sha256":"{}"}},
                "scopes":["process_spawn","topology_layout_mutate"],
                "resources":[{{"kind":"daemon"}}],
                "limits":{{"max_spawn_count":1}}
            }}]}}"#,
            "a".repeat(64)
        );
        write_policy(&path, &policy, 0o600);
        let executable = ExecutableIdentity {
            path: PathBuf::from("/usr/bin/client"),
            device: 1,
            inode: 2,
            owner_uid: 0,
            mode: 0o755,
            size: 1,
            sha256: "a".repeat(64),
        };
        let request = PolicyRequest {
            required_scopes: &[
                OperationScope::ProcessSpawn,
                OperationScope::TopologyLayoutMutate,
            ],
            any_scope: &[],
            resources: &[PolicyResource::Daemon],
            limits: RequestedLimits {
                spawn_count: Some(1),
                ..RequestedLimits::default()
            },
        };
        let mut store = PolicyStore::default();
        let lair = Topology::new();
        store.reload(Some(&path), &lair);

        assert!(store.authorize(&executable, &request, 1).is_some());
        assert!(store.authorize(&executable, &request, 1).is_none());
        store.reload(Some(&path), &lair);
        assert!(store.authorize(&executable, &request, 1).is_some());
        fs::remove_file(path).unwrap();
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "one publication snapshot scenario covers later Splints, dojos, reload, and deny-all"
    )]
    fn publication_snapshot_excludes_later_descendants_and_reloads_explicitly() {
        let original_id = SplintId::new();
        let (mut lair, lair_id, dojo_id) = topology_with_splint(original_id);
        let mut document: PolicyDocument = serde_json::from_value(serde_json::json!({
            "schema": "splinterm.policy.v2",
            "rules": [{
                "id": "dojo-reader",
                "executable": {
                    "path": "/usr/bin/client",
                    "sha256": "a".repeat(64),
                },
                "scopes": ["topology_metadata_read", "terminal_visible_read"],
                "resources": [{"kind": "lair", "lair_id": lair_id}],
                "limits": {"max_returned_rows": 40},
            }],
        }))
        .unwrap();
        validate_document(&document).unwrap();
        document.resolve_against(&lair).unwrap();

        let executable = ExecutableIdentity {
            path: PathBuf::from("/usr/bin/client"),
            device: 1,
            inode: 2,
            owner_uid: 0,
            mode: 0o755,
            size: 1,
            sha256: "a".repeat(64),
        };
        let original_resource = PolicyResource::Splint {
            lair_id,
            dojo_id,
            splint_id: original_id,
            incarnation: Some(1),
        };
        let original_request = PolicyRequest {
            required_scopes: &[OperationScope::TerminalVisibleRead],
            any_scope: &[],
            resources: &[original_resource],
            limits: RequestedLimits {
                returned_rows: Some(1),
                ..RequestedLimits::default()
            },
        };
        assert!(
            document
                .authorize(&executable, &original_request, 1)
                .is_some()
        );

        let added = splinterm_core::Splint::shell(PathBuf::from("/tmp"));
        let added_id = added.id;
        lair.split_splint_at(
            lair.revision(),
            original_id,
            added,
            splinterm_core::Axis::Horizontal,
            splinterm_core::SplitSide::Second,
            splinterm_core::SplitRatio::new(500).unwrap(),
        )
        .unwrap();
        let added_resource = PolicyResource::Splint {
            lair_id,
            dojo_id,
            splint_id: added_id,
            incarnation: Some(1),
        };
        let added_request = PolicyRequest {
            resources: &[added_resource],
            ..original_request
        };
        assert!(document.authorize(&executable, &added_request, 1).is_none());
        assert!(document.status(&executable, added_resource, 1).is_empty());

        let added_dojo = splinterm_core::Dojo::with_shell("terminal", PathBuf::from("/tmp"));
        let added_dojo_id = added_dojo.id;
        let added_dojo_splint_id = added_dojo.default_focus;
        lair.new_dojo_at(lair.revision(), lair_id, added_dojo)
            .unwrap();
        let added_dojo_resource = PolicyResource::Splint {
            lair_id,
            dojo_id: added_dojo_id,
            splint_id: added_dojo_splint_id,
            incarnation: Some(1),
        };
        let added_dojo_request = PolicyRequest {
            resources: &[added_dojo_resource],
            ..original_request
        };
        assert!(
            document
                .authorize(&executable, &added_dojo_request, 1)
                .is_none()
        );
        assert!(
            document
                .status(&executable, added_dojo_resource, 1)
                .is_empty()
        );
        let direct_dojo_resource = PolicyResource::Dojo {
            lair_id,
            dojo_id: added_dojo_id,
        };
        let direct_dojo_request = PolicyRequest {
            required_scopes: &[OperationScope::TopologyMetadataRead],
            any_scope: &[],
            resources: &[direct_dojo_resource],
            limits: RequestedLimits::default(),
        };
        assert!(
            document
                .authorize(&executable, &direct_dojo_request, 1)
                .is_none()
        );
        assert!(
            document
                .status(&executable, direct_dojo_resource, 1)
                .is_empty()
        );

        document.resolve_against(&lair).unwrap();
        assert!(document.authorize(&executable, &added_request, 1).is_some());
        assert_eq!(document.status(&executable, added_resource, 1).len(), 1);
        assert!(
            document
                .authorize(&executable, &added_dojo_request, 1)
                .is_some()
        );
        assert_eq!(
            document.status(&executable, added_dojo_resource, 1).len(),
            1
        );
        assert!(
            document
                .authorize(&executable, &direct_dojo_request, 1)
                .is_some()
        );
        assert_eq!(
            document.status(&executable, direct_dojo_resource, 1).len(),
            1
        );

        let mut absent: PolicyDocument = serde_json::from_value(serde_json::json!({
            "schema": "splinterm.policy.v2",
            "rules": [{
                "id": "missing-dojo",
                "executable": {
                    "path": "/usr/bin/client",
                    "sha256": "a".repeat(64),
                },
                "scopes": ["topology_metadata_read"],
                "resources": [{"kind": "dojo", "dojo_id": DojoId::new()}],
                "limits": {"deadline_ms": 1},
            }],
        }))
        .unwrap();
        assert!(absent.resolve_against(&lair).is_err());
        let candidate = PolicyCandidate {
            document: absent,
            diagnostic: None,
        };
        let mut store = PolicyStore::default();
        let generation = store.publish(candidate, &lair);
        assert!(generation.document.rules.is_empty());
        assert!(generation.diagnostic.is_some());
    }

    #[test]
    fn exact_and_current_incarnations_remain_distinct_after_publication() {
        let splint_id = SplintId::new();
        let (lair, lair_id, dojo_id) = topology_with_splint(splint_id);
        let executable = ExecutableIdentity {
            path: PathBuf::from("/usr/bin/client"),
            device: 1,
            inode: 2,
            owner_uid: 0,
            mode: 0o755,
            size: 1,
            sha256: "a".repeat(64),
        };
        let make_document = |incarnation: serde_json::Value| {
            serde_json::from_value::<PolicyDocument>(serde_json::json!({
                "schema": "splinterm.policy.v2",
                "rules": [{
                    "id": "incarnation-reader",
                    "executable": {
                        "path": "/usr/bin/client",
                        "sha256": "a".repeat(64),
                    },
                    "scopes": ["terminal_visible_read"],
                    "resources": [{
                        "kind": "splint",
                        "splint_id": splint_id,
                        "incarnation": incarnation,
                    }],
                    "limits": {"max_returned_rows": 1},
                }],
            }))
            .unwrap()
        };
        let resource = PolicyResource::Splint {
            lair_id,
            dojo_id,
            splint_id,
            incarnation: Some(2),
        };
        let request = PolicyRequest {
            required_scopes: &[OperationScope::TerminalVisibleRead],
            any_scope: &[],
            resources: &[resource],
            limits: RequestedLimits {
                returned_rows: Some(1),
                ..RequestedLimits::default()
            },
        };

        let mut exact = make_document(serde_json::json!(1));
        exact.resolve_against(&lair).unwrap();
        assert!(exact.authorize(&executable, &request, 1).is_none());

        let mut current = make_document(serde_json::json!("current"));
        current.resolve_against(&lair).unwrap();
        assert!(current.authorize(&executable, &request, 1).is_some());
    }

    #[test]
    fn resolved_expansion_is_deduplicated_and_bounded() {
        let splint_id = SplintId::new();
        let (mut lair, lair_id, dojo_id) = topology_with_splint(splint_id);
        let mut deduplicated: PolicyDocument = serde_json::from_value(serde_json::json!({
            "schema": "splinterm.policy.v2",
            "rules": [{
                "id": "overlap",
                "executable": {
                    "path": "/usr/bin/client",
                    "sha256": "a".repeat(64),
                },
                "scopes": ["terminal_visible_read"],
                "resources": [
                    {"kind": "lair", "lair_id": lair_id},
                    {"kind": "dojo", "dojo_id": dojo_id},
                    {"kind": "splint", "splint_id": splint_id, "incarnation": "current"}
                ],
                "limits": {"max_returned_rows": 1},
            }],
        }))
        .unwrap();
        deduplicated.resolve_against(&lair).unwrap();
        assert_eq!(deduplicated.resolved_resources["overlap"].len(), 3);

        for _ in 0..256 {
            let dojo = splinterm_core::Dojo::with_shell("terminal", PathBuf::from("/tmp"));
            lair.new_dojo_at(lair.revision(), lair_id, dojo).unwrap();
        }
        assert!(deduplicated.resolve_against(&lair).is_err());
    }

    #[test]
    fn rejects_unsafe_mode_symlink_duplicate_and_expired_rules() {
        let path = test_path("unsafe");
        write_policy(&path, &valid_policy(), 0o644);
        assert!(inspect_file(&path).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

        let link = test_path("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(inspect_file(&link).is_err());
        fs::remove_file(link).unwrap();

        let duplicate = valid_policy().replace(
            "]\n            }",
            ",\n              {\"id\":\"reader\",\"executable\":{\"path\":\"/usr/bin/client\",\"sha256\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"},\"scopes\":[\"input\"],\"resources\":[{\"kind\":\"daemon\"}],\"limits\":{\"deadline_ms\":1}}]\n            }",
        );
        write_policy(&path, &duplicate, 0o600);
        assert!(inspect_file(&path).is_err());

        let expired =
            valid_policy().replace("\"scopes\"", "\"expires_at_unix_seconds\":1,\"scopes\"");
        write_policy(&path, &expired, 0o600);
        assert!(inspect_file(&path).is_err());
        fs::remove_file(path).unwrap();
    }
}
