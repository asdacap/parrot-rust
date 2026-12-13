use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use parrot_domain::values::config::{
    PathPlatform, PlatformPath, SkillConfigEntry, SkillConfiguration,
};

use super::environment;
use super::node::{
    Kind, Node, Style, boolean, mapping, nonnegative_integer, positive_integer, scalar_or_empty,
    validate_keys,
};
use super::opaque_json::json_string;
use super::{ConfigError, Result};

/// Configuration collection exposing the source's read-only list API.
///
/// ```compile_fail
/// use parrot_foundation::config::runtime::ReadOnlyCollection;
/// let mut prefixes = ReadOnlyCollection::new(vec!["git status".to_owned()]);
/// prefixes.push("git reset".to_owned());
/// ```
///
/// ```compile_fail
/// use parrot_foundation::config::runtime::ReadOnlyCollection;
/// let mut prefixes = ReadOnlyCollection::new(vec!["git status".to_owned()]);
/// prefixes[0] = "git reset".to_owned();
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReadOnlyCollection<T> {
    values: Vec<T>,
}

impl<T> ReadOnlyCollection<T> {
    pub fn new(values: Vec<T>) -> Self {
        Self { values }
    }

    pub fn as_slice(&self) -> &[T] {
        &self.values
    }

    pub fn iter(&self) -> std::slice::Iter<'_, T> {
        self.values.iter()
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

impl<T> std::ops::Deref for ReadOnlyCollection<T> {
    type Target = [T];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

pub const PROFILE_IDS: [&str; 10] = [
    "general",
    "coordinator",
    "build",
    "plan",
    "query",
    "explorer",
    "review",
    "worker",
    "agent-task-payload",
    "thinker",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SandboxRuleAction {
    AllowWrite,
    DenyRead,
    AllowRead,
    DenyWrite,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SandboxRule {
    pub path: String,
    pub action: SandboxRuleAction,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProfileConfig {
    pub prompt: String,
    pub usage: String,
    pub allowed_tools: Option<Vec<String>>,
    pub max_turns: i32,
    pub recursion_limit: i32,
    pub read_only: bool,
    pub is_user_selectable: bool,
    pub is_agent_selectable: bool,
    pub sandbox_rules: Vec<SandboxRule>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CliUtilityCandidates {
    pub expected: Vec<String>,
    pub optional: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompactionConfig {
    pub trigger_percent: i32,
    pub target_percent: i32,
    pub maximum_input_tokens: i32,
    /// Hard cap on requested output tokens; zero disables it.
    pub maximum_output_tokens: i32,
    pub summary_output_tokens: i32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FilterConfig {
    pub enabled: bool,
    pub max_unfiltered_token_window: i64,
    pub filter_batch_size: i64,
    pub min_saving_percent: i32,
}

impl Default for FilterConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_unfiltered_token_window: 32 * 1024,
            filter_batch_size: 16 * 1024,
            min_saving_percent: 10,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentTaskForkHistoryMode {
    Dependency,
    Parent,
    Empty,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentTaskConfig {
    pub extra_concurrent_tasks: i32,
    pub maximum_attempts: i32,
    pub maximum_response_repairs: i32,
    pub fork_history_mode: AgentTaskForkHistoryMode,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OutputSchemaConfig {
    pub maximum_response_repairs: i32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RequestLimitsConfig {
    pub image_bytes_per_tool_cycle: i32,
    pub image_bytes_per_read: i32,
    pub provider_request_bytes: i32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImageUploadConfig {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub key_prefix: String,
    pub public_base_url: String,
    pub access_key_env: String,
    pub secret_key_env: String,
}

pub use parrot_domain::values::tools::ConfiguredToolDefinition;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AgentLimitsConfig {
    pub disable_recursion_limit: bool,
}

impl Default for AgentLimitsConfig {
    fn default() -> Self {
        Self {
            disable_recursion_limit: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum McpTransport {
    Stdio,
    Http,
}

impl McpTransport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Http => "http",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct McpServerConfig {
    pub transport: McpTransport,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: Option<String>,
    pub url: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub enabled: bool,
    pub allow_insecure_localhost: bool,
    pub startup_timeout_ms: i32,
    pub call_timeout_ms: i32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeSettings {
    pub profiles: BTreeMap<String, ProfileConfig>,
    pub default_profile: String,
    pub cli_utilities: CliUtilityCandidates,
    pub read_only_exec_command_prefixes: ReadOnlyCollection<String>,
    pub disabled_tools: BTreeSet<String>,
    pub sandbox_rules: Vec<SandboxRule>,
    pub sandbox_enabled: bool,
    pub sandbox_dev_bind: ReadOnlyCollection<String>,
    pub inline_diff: bool,
    /// Whether file tools steer a short-path tip the first time a path under a
    /// variable root is touched.
    pub path_variable_tips: bool,
    pub compaction: CompactionConfig,
    pub filter: FilterConfig,
    pub agent_tasks: AgentTaskConfig,
    pub output_schema: OutputSchemaConfig,
    pub agent_send_to_parent: bool,
    pub agent_spawn_model_whitelist: Vec<String>,
    pub agent_limits: AgentLimitsConfig,
    pub tools: BTreeMap<String, ConfiguredToolDefinition>,
    pub mcp: BTreeMap<String, McpServerConfig>,
    pub live_buffer_rows: i32,
    /// -1 denotes the source's infinite timeout; all other values are positive milliseconds.
    pub user_input_timeout_ms: i32,
    pub agent_ask_timeout_ms: i32,
    pub exec_command_yield_after_ms: i32,
    pub exec_command_reject_sleep: bool,
    pub exec_command_strip_leading_sleep: bool,
    pub exec_command_summarize_stderr_on_success: bool,
    /// Rendered tool result text above this byte count spills to a blob file.
    pub tool_output_spill_limit_bytes: i32,
    /// Inline process output above this byte count spills to a blob file.
    pub process_output_spill_limit_bytes: i32,
    pub process_output_usefulness_enabled: bool,
    /// Number of previous steps that must repeat exactly, with no user steer and
    /// no wait or monitor tool call, before core steers a stall notice.
    pub stall_steps: i32,
    pub request_limits: RequestLimitsConfig,
    pub web_fetch_allow_private: bool,
    pub image_upload: Option<ImageUploadConfig>,
    pub skills: SkillConfiguration,
    directories: Vec<(String, String)>,
}

impl RuntimeSettings {
    pub fn read(
        root: &Node,
        user_root: &Node,
        environment: &BTreeMap<String, String>,
    ) -> Result<Self> {
        let mut directories = Vec::new();
        // Match source loading order: profiles validate before the remaining runtime settings.
        let profiles = read_profiles(root, environment, &mut directories)?;
        let inline_diff = root
            .get("inline_diff")
            .map(|v| boolean(Some(v), "inline_diff"))
            .transpose()?
            .unwrap_or(true);
        let web_fetch_allow_private = root
            .get("web_fetch")
            .and_then(|v| v.get("allow_private"))
            .and_then(Node::as_str)
            == Some("true");
        let request_limits = read_request_limits(root)?;
        let image_upload = read_image_upload(root)?;
        let sandbox_rules =
            read_sandbox_rules(root, "sandbox_rules", environment, &mut directories)?;
        let (sandbox_enabled, sandbox_dev_bind) = read_sandbox(root)?;
        let disabled_tools = read_disabled_tools(root)?;
        let default_profile = nonempty_scalar(root, "default_profile", "default_profile")?;
        if !profiles
            .get(&default_profile)
            .is_some_and(|profile| profile.is_user_selectable)
        {
            return Err(error("default_profile must name a user-selectable profile"));
        }
        let cli_utilities = read_cli_utilities(root)?;
        let read_only_exec_command_prefixes = read_prefixes(root)?;
        let user_input_timeout_ms = read_input_timeout(root, user_root)?;
        let agent_ask_timeout_ms =
            positive_integer(root, "agent_ask_timeout_ms", "agent_ask_timeout_ms")?;
        let exec_command_yield_after_ms = positive_integer(
            root,
            "exec_command_yield_after_ms",
            "exec_command_yield_after_ms",
        )?;
        let exec_command_reject_sleep = root
            .get("exec_command_reject_sleep")
            .map(|value| boolean(Some(value), "exec_command_reject_sleep"))
            .transpose()?
            .unwrap_or(true);
        let exec_command_strip_leading_sleep = root
            .get("exec_command_strip_leading_sleep")
            .map(|value| boolean(Some(value), "exec_command_strip_leading_sleep"))
            .transpose()?
            .unwrap_or(false);
        let exec_command_summarize_stderr_on_success = root
            .get("exec_command_summarize_stderr_on_success")
            .map(|value| boolean(Some(value), "exec_command_summarize_stderr_on_success"))
            .transpose()?
            .unwrap_or(true);
        let tool_output_spill_limit_bytes = if root.get("tool_output_spill_limit_bytes").is_some() {
            positive_integer(
                root,
                "tool_output_spill_limit_bytes",
                "tool_output_spill_limit_bytes",
            )?
        } else {
            64 * 1024
        };
        let process_output_spill_limit_bytes =
            if root.get("process_output_spill_limit_bytes").is_some() {
                positive_integer(
                    root,
                    "process_output_spill_limit_bytes",
                    "process_output_spill_limit_bytes",
                )?
            } else {
                2 * 1024
            };
        let process_output_usefulness_enabled = match root.get("process_output_usefulness_enabled")
        {
            Some(value) => boolean(Some(value), "process_output_usefulness_enabled")?,
            None => false,
        };
        let stall_steps = if root.get("stall_steps").is_some() {
            positive_integer(root, "stall_steps", "stall_steps")?
        } else {
            2
        };
        let live_buffer_rows = positive_integer(root, "live_buffer_rows", "live_buffer_rows")?;
        let compaction = read_compaction(root)?;
        let filter = read_filter(root)?;
        let agent_tasks = read_agent_tasks(root)?;
        let output_schema = read_output_schema(root)?;
        let agent_send_to_parent =
            boolean(root.get("agent_send_to_parent"), "agent_send_to_parent")?;
        let path_variable_tips = root
            .get("path_variable_tips")
            .map(|value| boolean(Some(value), "path_variable_tips"))
            .transpose()?
            .unwrap_or(true);
        let agent_spawn_model_whitelist = read_agent_spawn_model_whitelist(root)?;
        let agent_limits = AgentLimitsConfig {
            disable_recursion_limit: boolean(
                root.get("disable_recursion_limit"),
                "disable_recursion_limit",
            )?,
        };
        let tools = read_tool_definitions(root)?;
        let mcp = read_mcp_servers(root)?;
        let skills = read_skills(root)?;
        Ok(Self {
            profiles,
            default_profile,
            cli_utilities,
            read_only_exec_command_prefixes: ReadOnlyCollection::new(
                read_only_exec_command_prefixes,
            ),
            disabled_tools,
            sandbox_rules,
            sandbox_enabled,
            sandbox_dev_bind: ReadOnlyCollection::new(sandbox_dev_bind),
            inline_diff,
            path_variable_tips,
            compaction,
            filter,
            agent_tasks,
            output_schema,
            agent_send_to_parent,
            agent_spawn_model_whitelist,
            agent_limits,
            stall_steps,
            tools,
            mcp,
            live_buffer_rows,
            user_input_timeout_ms,
            agent_ask_timeout_ms,
            exec_command_yield_after_ms,
            exec_command_reject_sleep,
            exec_command_strip_leading_sleep,
            exec_command_summarize_stderr_on_success,
            tool_output_spill_limit_bytes,
            process_output_spill_limit_bytes,
            process_output_usefulness_enabled,
            request_limits,
            web_fetch_allow_private,
            image_upload,
            skills,
            directories,
        })
    }

    pub fn snapshot(&self) -> serde_json::Value {
        use serde_json::json;
        let rules = |rules: &[SandboxRule]| -> Vec<serde_json::Value> {
            rules
                .iter()
                .map(|rule| json!({"path":rule.path,"action":format!("{:?}",rule.action)}))
                .collect()
        };
        let profiles: serde_json::Map<String,serde_json::Value> = self.profiles.iter().map(|(id,p)| (id.clone(),json!({
            "prompt":p.prompt,"usage":p.usage,"allowedTools":p.allowed_tools,"maxTurns":p.max_turns,
            "recursionLimit":p.recursion_limit,"readOnly":p.read_only,"isUserSelectable":p.is_user_selectable,
            "isAgentSelectable":p.is_agent_selectable,"sandboxRules":rules(&p.sandbox_rules)
        }))).collect();
        let tools: serde_json::Map<String, serde_json::Value> = self
            .tools
            .iter()
            .map(|(name, t)| {
                (
                    name.clone(),
                    json!({"description":t.description,"parametersJson":t.parameters_json}),
                )
            })
            .collect();
        let upload=self.image_upload.as_ref().map(|u|json!({"endpoint":u.endpoint,"bucket":u.bucket,"region":u.region,"keyPrefix":u.key_prefix,"publicBaseUrl":u.public_base_url,"accessKeyEnv":u.access_key_env,"secretKeyEnv":u.secret_key_env}));
        let mcp: serde_json::Map<String, serde_json::Value> = self
            .mcp
            .iter()
            .map(|(name, server)| {
                (
                    name.clone(),
                    json!({
                        "transport":server.transport.as_str(),
                        "command":server.command,
                        "args":server.args,
                        "env":server.env,
                        "cwd":server.cwd,
                        "url":server.url,
                        "headers":server.headers,
                        "enabled":server.enabled,
                        "allowInsecureLocalhost":server.allow_insecure_localhost,
                        "startupTimeoutMs":server.startup_timeout_ms,
                        "callTimeoutMs":server.call_timeout_ms
                    }),
                )
            })
            .collect();
        json!({
            "profiles":profiles,"defaultProfile":self.default_profile,
            "cliUtilities":{"expected":self.cli_utilities.expected,"optional":self.cli_utilities.optional},
            "readOnlyExecCommandPrefixes":self.read_only_exec_command_prefixes.as_slice(),"disabledTools":self.disabled_tools,
            "sandboxRules":rules(&self.sandbox_rules),"sandboxEnabled":self.sandbox_enabled,"sandboxDevBind":self.sandbox_dev_bind.as_slice(),
            "inlineDiff":self.inline_diff,"compaction":{"triggerPercent":self.compaction.trigger_percent,"targetPercent":self.compaction.target_percent,"maximumInputTokens":self.compaction.maximum_input_tokens,"maximumOutputTokens":self.compaction.maximum_output_tokens,"summaryOutputTokens":self.compaction.summary_output_tokens},
            "filter":{"enabled":self.filter.enabled,"maxUnfilteredTokenWindow":self.filter.max_unfiltered_token_window,"filterBatchSize":self.filter.filter_batch_size,"minSavingPercent":self.filter.min_saving_percent},
            "agentTasks":{"maximumAttempts":self.agent_tasks.maximum_attempts,"maximumResponseRepairs":self.agent_tasks.maximum_response_repairs,"forkHistoryMode":format!("{:?}",self.agent_tasks.fork_history_mode)},
            "outputSchema":{"maximumResponseRepairs":self.output_schema.maximum_response_repairs},
            "agentSend":{"toParent":self.agent_send_to_parent,"spawnModelWhitelist":self.agent_spawn_model_whitelist},"toolDefinitions":tools,
            "agentLimits":{"disableRecursionLimit":self.agent_limits.disable_recursion_limit},
            "liveBufferRows":self.live_buffer_rows,"userInputTimeoutMs":self.user_input_timeout_ms,
            "execCommandYieldAfterMs":self.exec_command_yield_after_ms,
            "execCommandRejectSleep":self.exec_command_reject_sleep,
            "execCommandStripLeadingSleep":self.exec_command_strip_leading_sleep,
            "execCommandSummarizeStderrOnSuccess":self.exec_command_summarize_stderr_on_success,
            "toolOutputSpillLimitBytes":self.tool_output_spill_limit_bytes,
            "processOutputSpillLimitBytes":self.process_output_spill_limit_bytes,
            "processOutputUsefulnessEnabled":self.process_output_usefulness_enabled,
            "requestLimits":{"imageBytesPerToolCycle":self.request_limits.image_bytes_per_tool_cycle,"imageBytesPerRead":self.request_limits.image_bytes_per_read,"providerRequestBytes":self.request_limits.provider_request_bytes},
            "webFetch":{"allowPrivate":self.web_fetch_allow_private},"imageUpload":upload,
            "mcp":mcp,
            "skills":{"enabled":self.skills.enabled,"entries":self.skills.entries.iter().map(|entry|json!({"path":entry.path,"enabled":entry.enabled})).collect::<Vec<_>>()}
        })
    }

    /// Provision only directories admitted by validated `allow_write` rules.
    /// Call after all configuration sections have validated, as in the source loader.
    pub fn provision_directories(&self) -> Result<()> {
        for (path, field) in &self.directories {
            std::fs::create_dir_all(path)
                .map_err(|_| error(format!("{field} could not be created as a directory")))?;
        }
        Ok(())
    }
}

fn error(message: impl Into<String>) -> ConfigError {
    ConfigError::invalid_data(message.into())
}

fn section<'a>(root: &'a Node, key: &str) -> Result<&'a Node> {
    root.get(key)
        .filter(|v| v.as_mapping().is_some())
        .ok_or_else(|| error(format!("{key} must be a mapping")))
}

fn sequence<'a>(node: Option<&'a Node>, message: &str) -> Result<&'a [Node]> {
    node.and_then(Node::as_sequence)
        .ok_or_else(|| error(message))
}

fn plain_null(node: &Node) -> bool {
    node.style == Style::Plain && matches!(node.as_str(), Some("null" | "Null" | "NULL" | "~"))
}

pub fn nonempty_scalar(parent: &Node, key: &str, path: &str) -> Result<String> {
    parent
        .get(key)
        .filter(|node| !plain_null(node))
        .and_then(Node::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .ok_or_else(|| error(format!("{path} must be a non-empty string")))
}

pub fn validate_profiles(root: &Node, environment: &BTreeMap<String, String>) -> Result<()> {
    read_profiles(root, environment, &mut Vec::new()).map(|_| ())
}

fn read_profiles(
    root: &Node,
    environment: &BTreeMap<String, String>,
    directories: &mut Vec<(String, String)>,
) -> Result<BTreeMap<String, ProfileConfig>> {
    let profiles = section(root, "profiles")?;
    for (id, profile) in mapping(profiles, "profiles")? {
        let id = id
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| error("each profile must be a named mapping"))?;
        if profile.as_mapping().is_none() {
            return Err(error("each profile must be a named mapping"));
        }
        if !PROFILE_IDS.contains(&id) {
            return Err(error(format!("profiles.{id} is not supported")));
        }
        // `status` is removed from the source's effective profile before validation.
        let mut profile = profile.clone();
        profile.remove("status");
        validate_keys(
            &profile,
            &format!("profiles.{id}"),
            &[
                "prompt",
                "usage",
                "allowed_tools",
                "max_turns",
                "recursion_limit",
                "read_only",
                "is_user_selectable",
                "is_agent_selectable",
                "sandbox_rules",
            ],
        )?;
    }
    let mut result = BTreeMap::new();
    for id in PROFILE_IDS {
        let path = format!("profiles.{id}");
        let profile = profiles
            .get(id)
            .filter(|node| node.as_mapping().is_some())
            .ok_or_else(|| error(format!("{path} must be a mapping")))?;
        result.insert(
            id.to_owned(),
            ProfileConfig {
                prompt: super::templates::resolve_builtin_prompt(
                    nonempty_scalar(profile, "prompt", &format!("{path}.prompt"))?,
                    &format!("{path}.prompt"),
                )?,
                usage: nonempty_scalar(profile, "usage", &format!("{path}.usage"))?,
                allowed_tools: read_allowed_tools(profile, &format!("{path}.allowed_tools"))?,
                max_turns: positive_integer(profile, "max_turns", &format!("{path}.max_turns"))?,
                recursion_limit: nonnegative_integer(
                    profile,
                    "recursion_limit",
                    &format!("{path}.recursion_limit"),
                )?,
                read_only: boolean(profile.get("read_only"), &format!("{path}.read_only"))?,
                is_user_selectable: boolean(
                    profile.get("is_user_selectable"),
                    &format!("{path}.is_user_selectable"),
                )?,
                is_agent_selectable: boolean(
                    profile.get("is_agent_selectable"),
                    &format!("{path}.is_agent_selectable"),
                )?,
                sandbox_rules: read_sandbox_rules(
                    profile,
                    &format!("{path}.sandbox_rules"),
                    environment,
                    directories,
                )?,
            },
        );
    }
    Ok(result)
}

fn read_allowed_tools(parent: &Node, path: &str) -> Result<Option<Vec<String>>> {
    let Some(node) = parent.get("allowed_tools") else {
        return Ok(None);
    };
    if node.as_str() == Some("null") {
        return Ok(None);
    }
    let items = sequence(
        Some(node),
        &format!("{path} must be a string sequence or null"),
    )?;
    let mut result = Vec::new();
    for item in items {
        let value = item
            .as_str()
            .filter(|s| !s.is_empty() && s.trim() == *s && !result.iter().any(|v| v == s))
            .ok_or_else(|| {
                error(format!(
                    "{path} must contain unique nonblank untrimmed tool names"
                ))
            })?;
        result.push(value.to_owned());
    }
    Ok(Some(result))
}

fn read_cli_utilities(root: &Node) -> Result<CliUtilityCandidates> {
    let utilities = section(root, "cli_utilities")?;
    validate_keys(utilities, "cli_utilities", &["expected", "optional"])?;
    let read = |key: &str| -> Result<Vec<String>> {
        let path = format!("cli_utilities.{key}");
        let items = sequence(
            utilities.get(key),
            &format!("{path} must be a string sequence"),
        )?;
        let mut result = Vec::new();
        for item in items {
            let name = item.as_str().filter(|name| !name.is_empty() && !name.chars().any(char::is_whitespace)
                && !name.contains(['/', '\\']) && !result.iter().any(|existing|existing == name))
                .ok_or_else(||error(format!("{path} must contain unique nonempty utility names without whitespace or path separators")))?;
            result.push(name.to_owned());
        }
        Ok(result)
    };
    let expected = read("expected")?;
    let optional = read("optional")?
        .into_iter()
        .filter(|name| !expected.contains(name))
        .collect();
    Ok(CliUtilityCandidates { expected, optional })
}

fn read_prefixes(root: &Node) -> Result<Vec<String>> {
    let key = "read_only_exec_command_prefixes";
    let items = sequence(root.get(key), &format!("{key} must be a string sequence"))?;
    let mut result = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let value = item.as_str().filter(|s|!s.trim().is_empty() && s.trim()==*s && !plain_null(item) && !result.iter().any(|v|v==s))
            .ok_or_else(||error(format!("{key}[{index}] must be a unique nonblank string without leading or trailing whitespace")))?;
        result.push(value.to_owned());
    }
    Ok(result)
}

fn read_disabled_tools(root: &Node) -> Result<BTreeSet<String>> {
    let mut result = BTreeSet::new();
    let Some(node) = root.get("disabled_tools") else {
        return Ok(result);
    };
    for (name, value) in mapping(node, "disabled_tools")? {
        let name = name
            .as_str()
            .filter(|name| !name.is_empty() && name.trim() == *name)
            .ok_or_else(|| error("disabled_tools keys must be nonblank trimmed tool names"))?;
        if boolean(Some(value), &format!("disabled_tools.{name}"))? {
            result.insert(name.to_owned());
        }
    }
    Ok(result)
}

fn read_agent_spawn_model_whitelist(root: &Node) -> Result<Vec<String>> {
    let Some(node) = root.get("agent_spawn_model_whitelist") else {
        return Ok(Vec::new());
    };
    if plain_null(node) {
        return Ok(Vec::new());
    }
    let mut whitelist = Vec::new();
    for (index, item) in sequence(
        Some(node),
        "agent_spawn_model_whitelist must be a sequence of model selectors",
    )?
    .iter()
    .enumerate()
    {
        let value = item
            .as_str()
            .filter(|value| !value.trim().is_empty() && value.trim() == *value)
            .ok_or_else(|| {
                error(format!(
                    "agent_spawn_model_whitelist[{index}] must be a nonblank trimmed model selector"
                ))
            })?;
        whitelist.push(value.to_owned());
    }
    Ok(whitelist)
}

fn read_sandbox_rules(
    parent: &Node,
    path: &str,
    environment: &BTreeMap<String, String>,
    directories: &mut Vec<(String, String)>,
) -> Result<Vec<SandboxRule>> {
    let Some(node) = parent.get("sandbox_rules") else {
        return Ok(Vec::new());
    };
    let mut result = Vec::new();
    for (index, item) in sequence(Some(node), &format!("{path} must be a sequence"))?
        .iter()
        .enumerate()
    {
        let required = format!("{path}.{index} requires scalar path and rule fields");
        if item.as_mapping().is_none() {
            return Err(error(required));
        }
        validate_keys(
            item,
            &format!("{path}.{index}"),
            &["path", "rule", "create_if_not_exist"],
        )?;
        let rule_path = item
            .get("path")
            .and_then(Node::as_str)
            .ok_or_else(|| error(&required))?;
        let action = item
            .get("rule")
            .and_then(Node::as_str)
            .ok_or_else(|| error(&required))?;
        let field = format!("{path}.{index}.path");
        let expanded = environment::resolve(rule_path, &field, environment)?;
        if expanded.trim().is_empty() || !expanded.starts_with('/') {
            return Err(error(format!(
                "{field} must resolve to a nonblank fully qualified path"
            )));
        }
        let action = match action {
            "allow_write" => SandboxRuleAction::AllowWrite,
            "deny_read" => SandboxRuleAction::DenyRead,
            "allow_read" => SandboxRuleAction::AllowRead,
            "deny_write" => SandboxRuleAction::DenyWrite,
            _ => {
                return Err(error(format!(
                    "{path}.{index}.rule has invalid action {action}"
                )));
            }
        };
        let create = item
            .get("create_if_not_exist")
            .map(|value| boolean(Some(value), &format!("{path}.{index}.create_if_not_exist")))
            .transpose()?
            .unwrap_or(false);
        if create && action != SandboxRuleAction::AllowWrite {
            return Err(error(format!(
                "{path}.{index}.create_if_not_exist is supported only for allow_write rules"
            )));
        }
        if !Path::new(&expanded).exists() && action == SandboxRuleAction::AllowWrite {
            if !create {
                continue;
            }
            directories.push((expanded.clone(), field));
        }
        result.push(SandboxRule {
            path: expanded,
            action,
        });
    }
    Ok(result)
}

pub fn read_sandbox(root: &Node) -> Result<(bool, Vec<String>)> {
    let Some(sandbox) = root.get("sandbox") else {
        return Ok((true, Vec::new()));
    };
    mapping(sandbox, "sandbox")?;
    validate_keys(sandbox, "sandbox", &["enabled", "dev_bind"])?;
    let enabled = boolean(sandbox.get("enabled"), "sandbox.enabled")?;
    let mut paths = Vec::new();
    for (index, node) in sequence(
        sandbox.get("dev_bind"),
        "sandbox.dev_bind must be a sequence",
    )?
    .iter()
    .enumerate()
    {
        let invalid = || {
            error(format!(
                "sandbox.dev_bind[{index}] must be an absolute device path under /dev"
            ))
        };
        let path = node
            .as_str()
            .filter(|value| !value.trim().is_empty() && value.starts_with('/') && !plain_null(node))
            .ok_or_else(invalid)?;
        // Source uses Path.GetFullPath here, not PlatformPath's macOS aliases.
        let normalized =
            PlatformPath::normalize(path, "/", PathPlatform::Unix).map_err(|_| invalid())?;
        if normalized != "/dev" && !normalized.starts_with("/dev/") {
            return Err(invalid());
        }
        paths.push(normalized);
    }
    Ok((enabled, paths))
}

fn read_compaction(root: &Node) -> Result<CompactionConfig> {
    let node = section(root, "compaction")?;
    validate_keys(
        node,
        "compaction",
        &[
            "trigger_percent",
            "target_percent",
            "maximum_input_tokens",
            "maximum_output_tokens",
            "summary_output_tokens",
        ],
    )?;
    let trigger_percent = positive_integer(node, "trigger_percent", "compaction.trigger_percent")?;
    let target_percent = positive_integer(node, "target_percent", "compaction.target_percent")?;
    if target_percent >= trigger_percent || trigger_percent > 99 {
        return Err(error(
            "compaction requires 1 <= target_percent < trigger_percent <= 99",
        ));
    }
    Ok(CompactionConfig {
        trigger_percent,
        target_percent,
        maximum_input_tokens: positive_integer(
            node,
            "maximum_input_tokens",
            "compaction.maximum_input_tokens",
        )?,
        maximum_output_tokens: nonnegative_integer(
            node,
            "maximum_output_tokens",
            "compaction.maximum_output_tokens",
        )?,
        summary_output_tokens: positive_integer(
            node,
            "summary_output_tokens",
            "compaction.summary_output_tokens",
        )?,
    })
}

fn read_filter(root: &Node) -> Result<FilterConfig> {
    let Some(node) = root
        .get("filter")
        .filter(|value| value.as_mapping().is_some())
    else {
        return Ok(FilterConfig::default());
    };
    validate_keys(
        node,
        "filter",
        &[
            "enabled",
            "max_unfiltered_token_window",
            "filter_batch_size",
            "min_saving_percent",
        ],
    )?;
    let enabled = match node.get("enabled") {
        Some(value) => boolean(Some(value), "filter.enabled")?,
        None => false,
    };
    Ok(FilterConfig {
        enabled,
        max_unfiltered_token_window: optional_positive_i64(
            node,
            "max_unfiltered_token_window",
            "filter.max_unfiltered_token_window",
        )?
        .unwrap_or(32 * 1024),
        filter_batch_size: optional_positive_i64(
            node,
            "filter_batch_size",
            "filter.filter_batch_size",
        )?
        .unwrap_or(16 * 1024),
        min_saving_percent: match node.get("min_saving_percent") {
            Some(_) => positive_integer(node, "min_saving_percent", "filter.min_saving_percent")?,
            None => 10,
        },
    })
}

fn optional_positive_i64(parent: &Node, key: &str, path: &str) -> Result<Option<i64>> {
    let Some(node) = parent.get(key) else {
        return Ok(None);
    };
    let text = node
        .as_str()
        .filter(|text| !text.is_empty() && text.bytes().all(|digit| digit.is_ascii_digit()))
        .and_then(|text| text.parse::<i64>().ok())
        .filter(|value| *value > 0);
    text.map(Some)
        .ok_or_else(|| ConfigError::invalid_data(format!("{path} must be a positive integer")))
}

fn read_agent_tasks(root: &Node) -> Result<AgentTaskConfig> {
    let node = section(root, "agent_tasks")?;
    if node.get("fork_parent_history").is_some() {
        return Err(error(
            "agent_tasks.fork_parent_history has been replaced by agent_tasks.fork_history_mode; use parent for true, empty for false, or dependency for the new default behavior",
        ));
    }
    validate_keys(
        node,
        "agent_tasks",
        &[
            "extra_concurrent_tasks",
            "maximum_attempts",
            "maximum_response_repairs",
            "fork_history_mode",
        ],
    )?;
    let fork_history_mode = match node.get("fork_history_mode").and_then(Node::as_str) {
        Some("dependency") => AgentTaskForkHistoryMode::Dependency,
        Some("parent") => AgentTaskForkHistoryMode::Parent,
        Some("empty") => AgentTaskForkHistoryMode::Empty,
        _ => {
            return Err(error(
                "agent_tasks.fork_history_mode must be dependency, parent, or empty",
            ));
        }
    };
    if node.get("extra_concurrent_tasks").is_some_and(|value| {
        !matches!(value.style, Style::Plain | Style::Any)
            || !matches!(value.tag.as_str(), "" | "tag:yaml.org,2002:int")
    }) {
        return Err(error(
            "agent_tasks.extra_concurrent_tasks must be a non-negative integer",
        ));
    }
    Ok(AgentTaskConfig {
        extra_concurrent_tasks: nonnegative_integer(
            node,
            "extra_concurrent_tasks",
            "agent_tasks.extra_concurrent_tasks",
        )?,
        maximum_attempts: positive_integer(
            node,
            "maximum_attempts",
            "agent_tasks.maximum_attempts",
        )?,
        maximum_response_repairs: positive_integer(
            node,
            "maximum_response_repairs",
            "agent_tasks.maximum_response_repairs",
        )?,
        fork_history_mode,
    })
}

fn read_output_schema(root: &Node) -> Result<OutputSchemaConfig> {
    const DEFAULT_MAXIMUM_RESPONSE_REPAIRS: i32 = 3;
    let Some(node) = root.get("output_schema") else {
        return Ok(OutputSchemaConfig {
            maximum_response_repairs: DEFAULT_MAXIMUM_RESPONSE_REPAIRS,
        });
    };
    if node.as_mapping().is_none() {
        return Err(error("output_schema must be a mapping"));
    }
    validate_keys(node, "output_schema", &["maximum_response_repairs"])?;
    Ok(OutputSchemaConfig {
        maximum_response_repairs: match node.get("maximum_response_repairs") {
            Some(_) => positive_integer(
                node,
                "maximum_response_repairs",
                "output_schema.maximum_response_repairs",
            )?,
            None => DEFAULT_MAXIMUM_RESPONSE_REPAIRS,
        },
    })
}

fn read_input_timeout(root: &Node, user: &Node) -> Result<i32> {
    let (parent, key) = if user.get("user_input_timeout_ms").is_some() {
        (user, "user_input_timeout_ms")
    } else if user.get("permission_request_timeout_ms").is_some() {
        (user, "permission_request_timeout_ms")
    } else {
        (root, "user_input_timeout_ms")
    };
    if parent.get(key).and_then(Node::as_str) == Some("-1") {
        return Ok(-1);
    }
    positive_integer(parent, key, key)
        .map_err(|_| error(format!("{key} must be a positive integer or -1")))
}

fn read_request_limits(root: &Node) -> Result<RequestLimitsConfig> {
    let node = section(root, "request_limits")?;
    validate_keys(
        node,
        "request_limits",
        &[
            "image_bytes_per_tool_cycle",
            "image_bytes_per_read",
            "provider_request_bytes",
        ],
    )?;
    Ok(RequestLimitsConfig {
        image_bytes_per_tool_cycle: positive_integer(
            node,
            "image_bytes_per_tool_cycle",
            "request_limits.image_bytes_per_tool_cycle",
        )?,
        image_bytes_per_read: positive_integer(
            node,
            "image_bytes_per_read",
            "request_limits.image_bytes_per_read",
        )?,
        provider_request_bytes: positive_integer(
            node,
            "provider_request_bytes",
            "request_limits.provider_request_bytes",
        )?,
    })
}

fn read_image_upload(root: &Node) -> Result<Option<ImageUploadConfig>> {
    let Some(node) = root.get("image_upload") else {
        return Ok(None);
    };
    mapping(node, "image_upload")?;
    validate_keys(
        node,
        "image_upload",
        &[
            "endpoint",
            "bucket",
            "region",
            "key_prefix",
            "public_base_url",
            "access_key_env",
            "secret_key_env",
        ],
    )?;
    let bucket = scalar_or_empty(node, "bucket");
    if !(3..=63).contains(&bucket.len())
        || !bucket
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'))
        || !bucket
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        || !bucket
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
    {
        return Err(error("image_upload.bucket must be a valid S3 bucket name"));
    }
    let key_prefix = if node.get("key_prefix").is_some() {
        scalar_or_empty(node, "key_prefix")
    } else {
        "parrot/".to_owned()
    };
    if !key_prefix
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'.' | b'-'))
    {
        return Err(error(
            "image_upload.key_prefix may contain only letters, digits, '/', '_', '.', and '-'",
        ));
    }
    let endpoint = read_https_url(node, "endpoint")?;
    let public_base_url = if scalar_or_empty(node, "public_base_url").is_empty() {
        String::new()
    } else {
        read_https_url(node, "public_base_url")?
    };
    Ok(Some(ImageUploadConfig {
        endpoint,
        bucket,
        region: if node.get("region").is_some() {
            scalar_or_empty(node, "region")
        } else {
            "us-east-1".to_owned()
        },
        key_prefix,
        public_base_url,
        access_key_env: scalar_or_empty(node, "access_key_env"),
        secret_key_env: scalar_or_empty(node, "secret_key_env"),
    }))
}

fn read_https_url(node: &Node, key: &str) -> Result<String> {
    let value = scalar_or_empty(node, key);
    // WHATWG URL parsing repairs missing authority slashes and drops tabs in
    // hosts. Reject those malformed inputs before parsing.
    let authority = value
        .trim_matches([' ', '\t', '\r', '\n'])
        .split_once(':')
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("https"))
        .and_then(|(_, remainder)| remainder.strip_prefix("//"))
        .map(|remainder| remainder.split(['/', '\\', '?', '#']).next().unwrap_or(""));
    let authority_is_valid = authority.is_some_and(|host| {
        !host.is_empty() && !host.chars().any(|c| c.is_whitespace() || c.is_control())
    });
    let parsed = url::Url::parse(&value).ok();
    if !authority_is_valid
        || !parsed.as_ref().is_some_and(|uri| {
            uri.scheme() == "https"
                && uri.host_str().is_some_and(|host| !host.is_empty())
                && uri.query().is_none()
                && uri.fragment().is_none()
                && uri.username().is_empty()
                && uri.password().is_none()
        })
    {
        return Err(error(format!("image_upload.{key} must be an https URL")));
    }
    Ok(value)
}

pub fn canonical_skill_path(value: &str, field: &str) -> Result<String> {
    if !value.starts_with('/') {
        return Err(error(format!("{field} must be an absolute path")));
    }
    let normalized = PlatformPath::normalize(value, "/", PathPlatform::current())
        .map_err(|_| error(format!("{field} must be a valid absolute path")))?;
    Ok(if normalized == "/" {
        normalized
    } else {
        normalized.trim_end_matches('/').to_owned()
    })
}

pub fn read_skills(root: &Node) -> Result<SkillConfiguration> {
    let Some(node) = root.get("skills") else {
        return Ok(SkillConfiguration::default());
    };
    mapping(node, "skills")?;
    validate_keys(node, "skills", &["enabled", "entries"])?;
    let enabled = node
        .get("enabled")
        .map(|n| boolean(Some(n), "skills.enabled"))
        .transpose()?
        .unwrap_or(true);
    let mut entries: Vec<SkillConfigEntry> = Vec::new();
    if let Some(configured) = node.get("entries") {
        for (index, item) in sequence(Some(configured), "skills.entries must be a sequence")?
            .iter()
            .enumerate()
        {
            let path = format!("skills.entries[{index}]");
            mapping(item, &path)?;
            validate_keys(item, &path, &["path", "enabled"])?;
            let value = nonempty_scalar(item, "path", &format!("{path}.path"))?;
            let canonical = canonical_skill_path(&value, &format!("{path}.path"))?;
            let enabled = boolean(item.get("enabled"), &format!("{path}.enabled"))?;
            entries.retain(|entry| entry.path != canonical);
            entries.push(SkillConfigEntry {
                path: canonical,
                enabled,
            });
        }
    }
    Ok(SkillConfiguration::new(enabled, entries))
}

fn read_mcp_string_map(node: &Node, path: &str) -> Result<BTreeMap<String, String>> {
    let mut result = BTreeMap::new();
    for (key, value) in mapping(node, path)? {
        let key = key
            .as_str()
            .filter(|key| !key.is_empty() && key.trim() == *key)
            .ok_or_else(|| error(format!("{path} keys must be nonblank trimmed names")))?;
        let value = value
            .as_str()
            .filter(|value| !value.trim().is_empty() && value.trim() == *value)
            .ok_or_else(|| {
                error(format!(
                    "{path}.{key} must be a nonblank string without leading or trailing whitespace"
                ))
            })?;
        result.insert(key.to_owned(), value.to_owned());
    }
    Ok(result)
}

fn read_mcp_string_list(node: &Node, path: &str) -> Result<Vec<String>> {
    let mut result = Vec::new();
    for (index, item) in sequence(Some(node), &format!("{path} must be a string sequence"))?
        .iter()
        .enumerate()
    {
        let value = item
            .as_str()
            .filter(|value| !value.trim().is_empty() && value.trim() == *value)
            .ok_or_else(|| {
                error(format!(
                    "{path}[{index}] must be a nonblank string without leading or trailing whitespace"
                ))
            })?;
        result.push(value.to_owned());
    }
    Ok(result)
}

fn read_mcp_servers(root: &Node) -> Result<BTreeMap<String, McpServerConfig>> {
    let mut result = BTreeMap::new();
    let Some(node) = root.get("mcp") else {
        return Ok(result);
    };
    for (name, server) in mapping(node, "mcp")? {
        let name = name
            .as_str()
            .filter(|name| !name.is_empty() && name.trim() == *name)
            .ok_or_else(|| error("mcp keys must be nonblank trimmed server names"))?;
        if server.as_mapping().is_none() {
            return Err(error(format!("mcp.{name} must be a mapping")));
        }
        let path = format!("mcp.{name}");
        validate_keys(
            server,
            &path,
            &[
                "transport",
                "command",
                "args",
                "env",
                "cwd",
                "url",
                "headers",
                "enabled",
                "allow_insecure_localhost",
                "startup_timeout_ms",
                "call_timeout_ms",
            ],
        )?;
        let transport = match server.get("transport").and_then(Node::as_str) {
            Some("stdio") => McpTransport::Stdio,
            Some("http") => McpTransport::Http,
            _ => return Err(error(format!("{path}.transport must be 'stdio' or 'http'"))),
        };
        let stdio_only = ["command", "args", "env", "cwd"];
        let http_only = ["url", "headers"];
        let applied = match transport {
            McpTransport::Stdio => http_only.as_slice(),
            McpTransport::Http => stdio_only.as_slice(),
        };
        for key in applied {
            if server.get(key).is_some() {
                return Err(error(format!(
                    "{path}.{key} does not apply to the {} transport",
                    transport.as_str()
                )));
            }
        }
        let command = if transport == McpTransport::Stdio {
            Some(
                server
                    .get("command")
                    .and_then(Node::as_str)
                    .filter(|value| !value.trim().is_empty() && value.trim() == *value)
                    .map(str::to_owned)
                    .ok_or_else(|| {
                        error(format!("{path}.command must be a nonblank executable path"))
                    })?,
            )
        } else {
            None
        };
        let url = if transport == McpTransport::Http {
            Some(
                server
                    .get("url")
                    .and_then(Node::as_str)
                    .filter(|value| !value.trim().is_empty() && value.trim() == *value)
                    .map(str::to_owned)
                    .ok_or_else(|| error(format!("{path}.url must be a nonblank endpoint URL")))?,
            )
        } else {
            None
        };
        let args = match server.get("args") {
            Some(args) => read_mcp_string_list(args, &format!("{path}.args"))?,
            None => Vec::new(),
        };
        let env = match server.get("env") {
            Some(env) => read_mcp_string_map(env, &format!("{path}.env"))?,
            None => BTreeMap::new(),
        };
        let cwd = match server.get("cwd") {
            Some(cwd) => Some(
                cwd.as_str()
                    .filter(|value| !value.trim().is_empty() && value.trim() == *value)
                    .map(str::to_owned)
                    .ok_or_else(|| {
                        error(format!("{path}.cwd must be a nonblank working directory"))
                    })?,
            ),
            None => None,
        };
        let headers = match server.get("headers") {
            Some(headers) => read_mcp_string_map(headers, &format!("{path}.headers"))?,
            None => BTreeMap::new(),
        };
        let enabled = match server.get("enabled") {
            Some(node) => boolean(Some(node), &format!("{path}.enabled"))?,
            None => false,
        };
        let allow_insecure_localhost = match server.get("allow_insecure_localhost") {
            Some(node) => boolean(Some(node), &format!("{path}.allow_insecure_localhost"))?,
            None => false,
        };
        let startup_timeout_ms = match server.get("startup_timeout_ms") {
            Some(_) => nonnegative_integer(
                server,
                "startup_timeout_ms",
                &format!("{path}.startup_timeout_ms"),
            )?,
            None => 15000,
        };
        let call_timeout_ms = match server.get("call_timeout_ms") {
            Some(_) => nonnegative_integer(
                server,
                "call_timeout_ms",
                &format!("{path}.call_timeout_ms"),
            )?,
            None => 30000,
        };
        result.insert(
            name.to_owned(),
            McpServerConfig {
                transport,
                command,
                args,
                env,
                cwd,
                url,
                headers,
                enabled,
                allow_insecure_localhost,
                startup_timeout_ms,
                call_timeout_ms,
            },
        );
    }
    Ok(result)
}

pub fn read_tool_definitions(root: &Node) -> Result<BTreeMap<String, ConfiguredToolDefinition>> {
    let tools = section(root, "tools")?;
    let mut result = BTreeMap::new();
    for (name, node) in mapping(tools, "tools")? {
        let name = name
            .as_str()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| error("each tools entry must be a named mapping"))?;
        if node.as_mapping().is_none() {
            return Err(error("each tools entry must be a named mapping"));
        }
        let path = format!("tools.{name}");
        validate_keys(node, &path, &["description", "parameters"])?;
        let parameters = node
            .get("parameters")
            .filter(|node| node.as_mapping().is_some())
            .ok_or_else(|| error(format!("{path}.parameters must be a mapping")))?;
        validate_schema_descriptions(parameters, &format!("{path}.parameters"), false)?;
        let description = node
            .get("description")
            .filter(|node| !plain_null(node))
            .and_then(Node::as_str)
            .map(str::to_owned)
            .unwrap_or_default();
        let parameters_json = schema_json(parameters, &format!("{path}.parameters"))?;
        result.insert(
            name.to_owned(),
            ConfiguredToolDefinition {
                description,
                parameters_json,
            },
        );
    }
    Ok(result)
}

fn schema_map_keyword(name: &str) -> bool {
    matches!(
        name,
        "properties" | "patternProperties" | "dependentSchemas" | "$defs" | "definitions"
    )
}
fn schema_keyword(name: &str) -> bool {
    schema_map_keyword(name)
        || matches!(
            name,
            "items"
                | "additionalProperties"
                | "not"
                | "if"
                | "then"
                | "else"
                | "contains"
                | "propertyNames"
                | "unevaluatedProperties"
                | "unevaluatedItems"
                | "allOf"
                | "anyOf"
                | "oneOf"
                | "prefixItems"
        )
}

fn validate_schema_descriptions(node: &Node, path: &str, property_map: bool) -> Result<()> {
    match &node.kind {
        Kind::Mapping(entries) => {
            for (name, value) in entries {
                let name = name
                    .as_str()
                    .filter(|name| !name.is_empty())
                    .ok_or_else(|| {
                        error(format!("{path} must use non-empty scalar property names"))
                    })?;
                if !property_map
                    && name == "description"
                    && value.as_str().is_none_or(|s| s.is_empty())
                {
                    return Err(error(format!(
                        "{path}.description must be a non-empty scalar"
                    )));
                }
                if property_map || schema_keyword(name) {
                    validate_schema_descriptions(
                        value,
                        &format!("{path}.{name}"),
                        !property_map && schema_map_keyword(name),
                    )?;
                }
            }
        }
        Kind::Sequence(items) => {
            for (index, item) in items.iter().enumerate() {
                validate_schema_descriptions(item, &format!("{path}[{index}]"), false)?;
            }
        }
        Kind::Scalar(_) => {}
    }
    Ok(())
}

/// JSON schema conversion is intentionally distinct from provider-preference YamlJson:
/// quoting fixes strings, while unquoted JSON numbers retain their original lexemes.
pub fn schema_json(node: &Node, path: &str) -> Result<String> {
    match &node.kind {
        Kind::Mapping(entries) => {
            let mut values = Vec::new();
            for (key, value) in entries {
                let key = key.as_str().filter(|s| !s.is_empty()).ok_or_else(|| {
                    error(format!("{path} must use non-empty scalar property names"))
                })?;
                values.push(format!(
                    "{}:{}",
                    json_string(key),
                    schema_json(value, &format!("{path}.{key}"))?
                ));
            }
            Ok(format!("{{{}}}", values.join(",")))
        }
        Kind::Sequence(items) => {
            let values: Result<Vec<_>> = items
                .iter()
                .enumerate()
                .map(|(index, item)| schema_json(item, &format!("{path}[{index}]")))
                .collect();
            Ok(format!("[{}]", values?.join(",")))
        }
        Kind::Scalar(value) => {
            let value = value.as_deref();
            if node.style != Style::Plain {
                return Ok(json_string(value.unwrap_or("")));
            }
            match value {
                None | Some("null" | "Null" | "NULL" | "~") => Ok("null".to_owned()),
                Some("true" | "True" | "TRUE") => Ok("true".to_owned()),
                Some("false" | "False" | "FALSE") => Ok("false".to_owned()),
                Some(value) if is_json_number(value) => Ok(value.to_owned()),
                Some(
                    ".nan" | ".NaN" | ".NAN" | ".inf" | ".Inf" | ".INF" | "-.inf" | "-.Inf"
                    | "-.INF" | "+.inf" | "+.Inf" | "+.INF",
                ) => Err(error(format!("{path} must be representable as JSON"))),
                Some(value) => Ok(json_string(value)),
            }
        }
    }
}

fn is_json_number(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut index = usize::from(bytes.first() == Some(&b'-'));
    match bytes.get(index) {
        Some(b'0') => index += 1,
        Some(b'1'..=b'9') => {
            index += 1;
            while bytes.get(index).is_some_and(u8::is_ascii_digit) {
                index += 1;
            }
        }
        _ => return false,
    }
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        let start = index;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        if start == index {
            return false;
        }
    }
    if matches!(bytes.get(index), Some(b'e' | b'E')) {
        index += 1;
        if matches!(bytes.get(index), Some(b'+' | b'-')) {
            index += 1;
        }
        let start = index;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        if start == index {
            return false;
        }
    }
    index == bytes.len()
}
