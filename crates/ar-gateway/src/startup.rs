use crate::config::{compose_state_path, resolve_db_backing, DbBacking};
use crate::dedup::{DeliveryDedup, RecentDeliveries, SqliteDeliveries};
use crate::forgejo_review::recover_submissions;
use crate::forgejo_submissions::Submissions;
use crate::metrics::{Metrics, MetricsObserver};
use crate::poller::{ChatPoller, SharedCommentCursors, DEFAULT_POLL_INTERVAL};
use crate::ratelimit::TokenBucket;
use crate::{
    build_router, AppState, ChatDeps, GatewayInfo, GitHubChatDeps, GitHubDeps, ReadinessProbe,
    RuntimeIsolationPostureInfo,
};
use alloc::{fmt, sync::Arc};
use anyhow::{Context as _, Result};
use ar_forgejo::Client as ForgejoClient;
use ar_index::findings::FindingPr;
use ar_index::{
    InMemoryLearningsStore, InMemoryVectorStore, LearningsStore, SqliteLearningsStore,
    SqliteVectorStore, VectorStore,
};
use ar_llm::{ModelTier, OpenAiProvider, Router as LlmRouter};
use ar_orchestrator::outcomes::{EvaluationResult, OutcomeJudge, OutcomeObserver};
use ar_orchestrator::review_history::{InMemoryReviewHistory, ReviewHistory};
use ar_orchestrator::sqlite_history::SqliteReviewHistory;
use ar_orchestrator::{NoOpDispatcher, SpawningDispatcher};
use core::future::Future;
use core::{
    result::Result as StdResult,
    str::FromStr,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::{
    collections::HashMap,
    env, fs, io,
    path::{Component, Path, PathBuf},
    process::{self, Command as ProcessCommand},
    time::{SystemTime, UNIX_EPOCH},
};
#[cfg(unix)]
use tokio::signal::unix::{signal as unix_signal, SignalKind};
use tokio::sync::mpsc;
use tokio::{
    net::TcpListener,
    process::Command as AsyncCommand,
    signal,
    sync::{Mutex, OnceCell},
    time::{sleep, timeout},
};

/// The default API root for GitHub App requests.
const DEFAULT_GITHUB_API_URL: &str = "https://api.github.com";
/// Bound the number of pending close events across both hosts.
const OUTCOME_QUEUE_CAPACITY: usize = 128;

/// Prefix of a bundle or runtime installed in the Nix store.
const PACKAGED_NIX_STORE_PREFIX: &str = "/nix/store";

/// Defaults passed to the inner gateway process.
const STATIC_INNER_GATEWAY_ENV: &[(&str, &str)] = &[
    ("SSL_CERT_FILE", "/etc/ssl/certs/ca-bundle.crt"),
    ("PATH", "/bin"),
    ("AR_GATEWAY_BIND", "0.0.0.0:8080"),
    ("AR_GATEWAY_EXTERNAL_ISOLATION", "container"),
    ("RUST_LOG", "info,ar_gateway=debug"),
];

/// Environment settings required for every inner gateway process.
const REQUIRED_INNER_GATEWAY_ENV: &[&str] = &["LLM_BASE_URL"];

/// Required when the Forgejo provider is in use (any Forgejo variable set,
/// or no GitHub App configured).
const REQUIRED_FORGEJO_INNER_GATEWAY_ENV: &[&str] =
    &["WEBHOOK_SECRET", "FORGEJO_BASE_URL", "AR_FORGEJO_TOKEN"];

/// Required when any GitHub App variable is set.
const REQUIRED_GITHUB_INNER_GATEWAY_ENV: &[&str] = &[
    "GITHUB_APP_ID",
    "GITHUB_APP_PRIVATE_KEY",
    "GITHUB_WEBHOOK_SECRET",
];

/// Outer environment settings eligible for forwarding to the inner gateway.
const INNER_GATEWAY_ENV_ALLOWLIST: &[&str] = &[
    "AR_GATEWAY_BIND",
    "WEBHOOK_SECRET",
    "FORGEJO_BASE_URL",
    "AR_FORGEJO_TOKEN",
    "GITHUB_APP_ID",
    "GITHUB_APP_PRIVATE_KEY",
    "GITHUB_WEBHOOK_SECRET",
    "GITHUB_API_URL",
    "GITHUB_BOT_LOGIN",
    "GITHUB_BOT_NAME",
    "LLM_BASE_URL",
    "LLM_API_KEY",
    "LLM_REASONING_MODEL",
    "LLM_CHEAP_MODEL",
    "LLM_CHEAP_BASE_URL",
    "LLM_CHEAP_API_KEY",
    "LLM_EMBEDDING_MODEL",
    "LLM_EMBEDDING_BASE_URL",
    "LLM_EMBEDDING_API_KEY",
    "LLM_OMIT_TEMPERATURE",
    "AR_EMBED_INPUT_CAP_BYTES",
    "AR_EMBED_BATCH_SIZE",
    "AR_EMBED_NUM_CTX",
    "AR_BOT_LOGIN",
    "AR_BOT_NAME",
    "AR_CI_REVIEW_TOKEN",
    "AR_LEARNINGS_DB",
    "AR_HISTORY_DB",
    "AR_FINDINGS_DB",
    "AR_OUTCOME_EVALUATION",
    "AR_OUTCOME_MAX_JUDGED",
    "AR_VECTOR_DB",
    "AR_DEDUP_DB",
    "AR_DEDUP_CAPACITY",
    "AR_POLL_INTERVAL_SECS",
    "AR_READINESS_TTL_SECS",
    "AR_REVIEW_CONCURRENCY",
    "AR_LLM_MAX_INFLIGHT",
    "AR_WEBHOOK_RATE_PER_SEC",
    "AR_WEBHOOK_BURST",
    "AR_SEVERITY_FLOOR",
    "RUST_LOG",
];

/// Outer environment settings eligible for forwarding to the runtime itself.
const OCI_RUNTIME_ENV_ALLOWLIST: &[&str] = &["DBUS_SESSION_BUS_ADDRESS", "XDG_RUNTIME_DIR"];

/// Raw environment values used to resolve the gateway configuration.
#[derive(Clone, Copy)]
struct GatewayStartupEnvValues<'env> {
    /// Forgejo API token.
    ar_forgejo_token: Option<&'env str>,
    /// Listener address override.
    bind: Option<&'env str>,
    /// Forgejo API base URL.
    forgejo_base_url: Option<&'env str>,
    /// GitHub App configuration inputs.
    github: GitHubStartupEnvValues<'env>,
    /// Reasoning provider base URL.
    llm_base_url: Option<&'env str>,
    /// Reasoning model override.
    llm_reasoning_model: Option<&'env str>,
    /// Shared secret for Forgejo webhooks.
    webhook_secret: Option<&'env str>,
}

/// Raw GitHub App environment values.
#[derive(Clone, Copy, Default)]
struct GitHubStartupEnvValues<'env> {
    /// GitHub API base URL override.
    api_url: Option<&'env str>,
    /// GitHub App identifier as supplied in the environment.
    app_id: Option<&'env str>,
    /// GitHub App signing key in PEM format.
    private_key: Option<&'env str>,
    /// Shared secret for GitHub webhooks.
    webhook_secret: Option<&'env str>,
}

impl GitHubStartupEnvValues<'_> {
    /// Report whether any required GitHub App setting was supplied.
    fn any_set(&self) -> bool {
        self.app_id.is_some() || self.private_key.is_some() || self.webhook_secret.is_some()
    }
}

/// Validated gateway settings.
#[derive(Debug)]
struct GatewayStartupConfig {
    /// HTTP listener address.
    bind: String,
    /// Forgejo provider. Required unless a GitHub App is configured.
    forgejo: Option<ForgejoStartupConfig>,
    /// GitHub App provider, if configured.
    github: Option<GitHubStartupConfig>,
    /// Reasoning provider base URL.
    llm_base_url: String,
    /// Model used for the reasoning tier.
    llm_reasoning_model: String,
}

/// Validated Forgejo connection and webhook settings.
#[derive(Debug)]
struct ForgejoStartupConfig {
    /// Forgejo API base URL.
    base_url: String,
    /// Forgejo API token.
    token: String,
    /// Shared secret for Forgejo webhooks.
    webhook_secret: String,
}

/// Validated GitHub App connection and webhook settings.
#[derive(Debug)]
struct GitHubStartupConfig {
    /// GitHub API base URL.
    api_url: String,
    /// GitHub App identifier.
    app_id: u64,
    /// GitHub App signing key in PEM format.
    private_key: String,
    /// Shared secret for GitHub webhooks.
    webhook_secret: String,
}

/// Optional environment overrides for the Forgejo bot identity.
#[derive(Clone, Copy)]
struct BotIdentityEnvValues<'env> {
    /// Login used for self-message detection.
    login: Option<&'env str>,
    /// Name used to recognize mentions.
    name: Option<&'env str>,
}

/// Bot identity used by the gateway and chat handlers.
#[derive(Debug, PartialEq, Eq)]
struct EffectiveBotIdentity {
    /// Login used for self-message detection.
    login: String,
    /// Name used to recognize mentions.
    name: String,
}

/// Command-line options for gateway startup.
#[derive(Debug)]
#[expect(
    clippy::exhaustive_structs,
    reason = "Preserve external construction with a struct literal"
)]
pub struct StartupOptions {
    /// Run directly on the host instead of invoking the packaged launcher.
    pub bare: bool,
}

/// Result of launcher selection and any outer runtime invocation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum GatewayLaunchOutcome {
    /// Start the server in this process.
    ContinueInProcess,
    /// The outer process has already run the gateway through its runtime.
    OuterLauncherFinished,
}

/// Raw environment markers used for launcher selection.
#[derive(Clone, Copy)]
struct GatewayLauncherEnvValues<'env> {
    /// Explicit request to skip the packaged launcher.
    bare: Option<&'env str>,
    /// Marker for a process already running in an external container.
    external_isolation: Option<&'env str>,
}

/// An error from preparing or running the packaged OCI gateway.
#[derive(Debug)]
struct OciSetupDiagnostic {
    /// Original setup detail, sanitized before display.
    _detail: String,
}

/// Inputs for reporting how the gateway is isolated at runtime.
#[derive(Debug)]
struct RuntimeIsolationPostureInput<'env> {
    /// Explicit bare-mode marker.
    bare: Option<&'env str>,
    /// Marker set by an enclosing container.
    external_isolation: Option<&'env str>,
    /// Failure from OCI setup, if any.
    oci_setup_diagnostic: Option<OciSetupDiagnostic>,
    /// Target platform used to determine OCI support.
    target_os: &'env str,
}

/// The selected runtime isolation posture or reason it is unavailable.
#[derive(Debug, Eq, PartialEq)]
enum RuntimeIsolationPostureKind {
    /// Bare mode was explicitly requested.
    ExplicitBare,
    /// An enclosing container provides isolation.
    ExternalContainer,
    /// The packaged OCI launcher is the default on this platform.
    OciDefault,
    /// The packaged OCI environment could not be prepared.
    OciSetupFailure,
    /// The platform does not support the packaged launcher.
    UnsupportedPlatform,
}

/// Machine-readable and operator-facing descriptions of isolation.
#[derive(Debug)]
struct RuntimeIsolationPosture {
    /// Classification used by the gateway's info response.
    kind: RuntimeIsolationPostureKind,
    /// Explanation suitable for operator output.
    operator_detail: String,
    /// Short operator-facing label.
    operator_label: String,
}

impl From<RuntimeIsolationPosture> for RuntimeIsolationPostureInfo {
    #[inline]
    fn from(posture: RuntimeIsolationPosture) -> Self {
        Self {
            kind: match posture.kind {
                RuntimeIsolationPostureKind::OciDefault => "oci_default",
                RuntimeIsolationPostureKind::ExternalContainer => "external_container",
                RuntimeIsolationPostureKind::ExplicitBare => "explicit_bare",
                RuntimeIsolationPostureKind::OciSetupFailure => "oci_setup_failed",
                RuntimeIsolationPostureKind::UnsupportedPlatform => "unsupported_platform",
            },
            label: posture.operator_label,
            detail: posture.operator_detail,
        }
    }
}

/// Paths supplied to the packaged launcher.
#[derive(Clone, Copy, Debug)]
struct EmbeddedOciGatewayInputs<'paths> {
    /// Path to the packaged bundle.
    bundle_path: &'paths Path,
    /// Path to the packaged runtime executable.
    runtime_path: &'paths Path,
}

/// Raw launcher paths supplied by the packaging wrapper.
#[derive(Clone, Copy, Debug)]
struct EmbeddedOciGatewayEnvValues<'env> {
    /// Bundle path from the wrapper environment.
    bundle_path: Option<&'env str>,
    /// Runtime executable path from the wrapper environment.
    runtime_path: Option<&'env str>,
}

/// Command prepared for the outer OCI runtime process.
#[derive(Debug)]
struct PackagedOciRuntimeCommand {
    /// Runtime command-line arguments.
    args: Vec<PathBuf>,
    /// Whether to clear inherited environment variables.
    clear_ambient_env: bool,
    /// Environment variables to set for the runtime process.
    env: Vec<(String, String)>,
    /// Path to the runtime executable.
    program: PathBuf,
}

impl OciSetupDiagnostic {
    /// Capture a setup error before sanitizing it for display.
    fn new(detail: impl Into<String>) -> Self {
        Self {
            _detail: detail.into(),
        }
    }

    /// Render the detail suitable for operator-facing output.
    #[expect(
        clippy::used_underscore_binding,
        reason = "Preserve the field name in derived debug output"
    )]
    fn public_detail(&self) -> String {
        sanitize_oci_setup_detail(&self._detail)
    }
}

impl fmt::Display for OciSetupDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.public_detail())
    }
}

impl GatewayStartupConfig {
    /// Validate environment values and resolve default startup settings.
    fn from_env_values(values: GatewayStartupEnvValues<'_>) -> Result<Self> {
        let llm_reasoning_model = values
            .llm_reasoning_model
            .unwrap_or("qwen2.5-coder:32b")
            .to_owned();

        if llm_reasoning_model.trim().is_empty() {
            anyhow::bail!(
                "LLM_REASONING_MODEL is set to an empty/whitespace value; \
                 unset it to take the default (qwen2.5-coder:32b) or set \
                 a real model name"
            );
        }

        let github = if values.github.any_set() {
            let app_id = values
                .github
                .app_id
                .context("GITHUB_APP_ID is required when a GitHub App is configured")?
                .trim()
                .parse::<u64>()
                .ok()
                .context("GITHUB_APP_ID must be the numeric GitHub App id")?;
            let private_key = values
                .github
                .private_key
                .context("GITHUB_APP_PRIVATE_KEY is required when a GitHub App is configured")?;
            let webhook_secret = values
                .github
                .webhook_secret
                .context("GITHUB_WEBHOOK_SECRET is required when a GitHub App is configured")?;
            Some(GitHubStartupConfig {
                app_id,
                // Env files commonly carry PEMs on one line with `\n` escapes.
                private_key: private_key.replace("\\n", "\n"),
                webhook_secret: webhook_secret.to_owned(),
                api_url: values
                    .github
                    .api_url
                    .unwrap_or(DEFAULT_GITHUB_API_URL)
                    .to_owned(),
            })
        } else {
            None
        };

        // Forgejo stays mandatory unless the operator configured GitHub
        // instead, preserving the original single-provider contract.
        let forgejo_requested = values.forgejo_base_url.is_some()
            || values.ar_forgejo_token.is_some()
            || github.is_none();
        let forgejo = if forgejo_requested {
            Some(ForgejoStartupConfig {
                webhook_secret: values
                    .webhook_secret
                    .context("WEBHOOK_SECRET is required")?
                    .to_owned(),
                base_url: values
                    .forgejo_base_url
                    .context("FORGEJO_BASE_URL is required")?
                    .to_owned(),
                token: values
                    .ar_forgejo_token
                    .context("AR_FORGEJO_TOKEN is required")?
                    .to_owned(),
            })
        } else {
            None
        };

        Ok(Self {
            bind: values.bind.unwrap_or("0.0.0.0:8080").to_owned(),
            forgejo,
            github,
            llm_base_url: values
                .llm_base_url
                .context("LLM_BASE_URL is required")?
                .to_owned(),
            llm_reasoning_model,
        })
    }
}

/// Remove sensitive details from the launcher error presented to operators.
fn sanitize_oci_setup_detail(detail: &str) -> String {
    redact_run_secrets_path_suffix(detail)
        .replace("secret-bearing", "[redacted]")
        .replace("ar-token", "[redacted]")
}

/// Redact secret path suffixes from an OCI setup diagnostic.
#[expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::string_slice,
    reason = "Offsets stay within the string and slices end at ASCII delimiters or the string boundary"
)]
fn redact_run_secrets_path_suffix(detail: &str) -> String {
    const SECRET_PATH_PREFIX: &str = "/run/secrets/";
    let mut sanitized = String::with_capacity(detail.len());
    let mut cursor = 0;

    while let Some(relative_start) = detail[cursor..].find(SECRET_PATH_PREFIX) {
        let start = cursor + relative_start;
        sanitized.push_str(&detail[cursor..start]);

        let mut end = start + SECRET_PATH_PREFIX.len();
        while end < detail.len() {
            let byte = detail.as_bytes()[end];
            if byte.is_ascii_whitespace() || matches!(byte, b';' | b',' | b')' | b']' | b'}') {
                break;
            }
            end += 1;
        }

        sanitized.push_str("[redacted]");
        cursor = end;
    }

    sanitized.push_str(&detail[cursor..]);
    sanitized
}

/// Select the startup mode using the environment markers and OCI preparation result.
fn select_gateway_launcher(
    values: GatewayLauncherEnvValues<'_>,
    prepare_oci: impl FnOnce() -> StdResult<GatewayLaunchOutcome, OciSetupDiagnostic>,
) -> Result<GatewayLaunchOutcome> {
    if values.external_isolation == Some("container") {
        tracing::info!(
            "external container isolation marker detected; embedded OCI launcher skipped because this process is already expected to run inside the packaged container boundary"
        );
        return Ok(GatewayLaunchOutcome::ContinueInProcess);
    }

    let use_oci = match values.bare.map(str::trim).map(str::to_ascii_lowercase) {
        None => true,
        Some(value) if matches!(value.as_str(), "1" | "true" | "yes" | "on") => false,
        Some(value) if matches!(value.as_str(), "0" | "false" | "no" | "off") => true,
        Some(_) => anyhow::bail!(
            "AR_GATEWAY_BARE has an unrecognized value; use true/false, yes/no, on/off, or 1/0"
        ),
    };

    if use_oci {
        prepare_oci().map_err(|diagnostic| {
            anyhow::anyhow!(
                "OCI gateway launcher setup failed: {diagnostic}; set AR_GATEWAY_BARE (or pass --bare) to opt out"
            )
        })
    } else {
        tracing::warn!("{}", explicit_bare_gateway_mode_warning());
        Ok(GatewayLaunchOutcome::ContinueInProcess)
    }
}

/// Return the warning shown when bare mode is explicitly requested.
fn explicit_bare_gateway_mode_warning() -> &'static str {
    "Warning: bare gateway mode selected; only application-level controls are active, not container-equivalent isolation."
}

/// Derive the isolation posture and its operator-facing explanation.
fn classify_runtime_isolation_posture(
    input: RuntimeIsolationPostureInput<'_>,
) -> Result<RuntimeIsolationPosture> {
    if input.target_os != "linux" {
        return Ok(RuntimeIsolationPosture {
            kind: RuntimeIsolationPostureKind::UnsupportedPlatform,
            operator_label: "unsupported platform".to_owned(),
            operator_detail:
                "Embedded OCI isolation is unavailable on this platform; run in bare mode or provide external isolation.".to_owned(),
        });
    }

    if input.external_isolation == Some("container") {
        return Ok(RuntimeIsolationPosture {
            kind: RuntimeIsolationPostureKind::ExternalContainer,
            operator_label: "external container isolation".to_owned(),
            operator_detail: "Gateway is already inside an externally provided container boundary."
                .to_owned(),
        });
    }

    let use_oci = match input.bare.map(str::trim).map(str::to_ascii_lowercase) {
        None => true,
        Some(value) if matches!(value.as_str(), "1" | "true" | "yes" | "on") => false,
        Some(value) if matches!(value.as_str(), "0" | "false" | "no" | "off") => true,
        Some(_) => anyhow::bail!(
            "AR_GATEWAY_BARE has an unrecognized value; use true/false, yes/no, on/off, or 1/0"
        ),
    };

    if !use_oci {
        return Ok(RuntimeIsolationPosture {
            kind: RuntimeIsolationPostureKind::ExplicitBare,
            operator_label: "bare gateway mode".to_owned(),
            operator_detail: explicit_bare_gateway_mode_warning().to_owned(),
        });
    }

    if let Some(diagnostic) = input.oci_setup_diagnostic {
        return Ok(RuntimeIsolationPosture {
            kind: RuntimeIsolationPostureKind::OciSetupFailure,
            operator_label: "OCI setup failed".to_owned(),
            operator_detail: format!(
                "OCI setup failed: {diagnostic}; set AR_GATEWAY_BARE to opt out"
            ),
        });
    }

    Ok(RuntimeIsolationPosture {
        kind: RuntimeIsolationPostureKind::OciDefault,
        operator_label: "packaged OCI container isolation".to_owned(),
        operator_detail: "Gateway uses embedded OCI container-equivalent isolation by default."
            .to_owned(),
    })
}

/// Combine the CLI startup options with the environment to choose a launcher.
#[expect(
    clippy::needless_pass_by_value,
    reason = "Launcher selection owns the startup options supplied by callers"
)]
fn select_gateway_launcher_for_startup_options(
    options: StartupOptions,
    values: GatewayLauncherEnvValues<'_>,
    prepare_oci: impl FnOnce() -> StdResult<GatewayLaunchOutcome, OciSetupDiagnostic>,
) -> Result<GatewayLaunchOutcome> {
    let bare = if options.bare {
        Some("true")
    } else {
        values.bare
    };

    select_gateway_launcher(
        GatewayLauncherEnvValues {
            bare,
            external_isolation: values.external_isolation,
        },
        prepare_oci,
    )
}

/// Validate the packaged inputs before invoking the launcher.
fn prepare_embedded_oci_gateway_with_inputs(
    inputs: EmbeddedOciGatewayInputs<'_>,
    launch: impl FnOnce(
        EmbeddedOciGatewayInputs<'_>,
    ) -> StdResult<GatewayLaunchOutcome, OciSetupDiagnostic>,
) -> StdResult<GatewayLaunchOutcome, OciSetupDiagnostic> {
    validate_packaged_oci_input_paths(inputs)?;

    launch(inputs)
}

/// Check that both OCI inputs match an expected packaging layout.
fn validate_packaged_oci_input_paths(
    inputs: EmbeddedOciGatewayInputs<'_>,
) -> StdResult<(), OciSetupDiagnostic> {
    validate_packaged_path_shape("bundle", inputs.bundle_path)?;
    validate_packaged_path_shape("runtime", inputs.runtime_path)?;

    if inputs.bundle_path.starts_with(PACKAGED_NIX_STORE_PREFIX)
        && inputs.runtime_path.starts_with(PACKAGED_NIX_STORE_PREFIX)
    {
        return Ok(());
    }

    if let Some(release_root) = portable_release_root_for_bundle(inputs.bundle_path) {
        let runtime_launcher = release_root.join("bin").join("youki");
        if inputs.runtime_path == runtime_launcher {
            return Ok(());
        }
    }

    Err(OciSetupDiagnostic::new(
        "packaged OCI bundle and runtime paths must be package-resolved under /nix/store or a matching portable release root",
    ))
}

/// Get the portable release root from its packaged bundle path.
fn portable_release_root_for_bundle(bundle_path: &Path) -> Option<&Path> {
    let nix_dir = bundle_path.ancestors().find_map(|ancestor| {
        let nix_dir = ancestor.parent()?;
        (ancestor.file_name().is_some_and(|name| name == "store")
            && nix_dir.file_name().is_some_and(|name| name == "nix"))
        .then_some(nix_dir)
    })?;

    let release_root = nix_dir.parent()?;
    (release_root != Path::new("/")).then_some(release_root)
}

/// Validate a packaged input's path shape.
fn validate_packaged_path_shape(kind: &str, path: &Path) -> StdResult<(), OciSetupDiagnostic> {
    if path.as_os_str().is_empty() {
        return Err(OciSetupDiagnostic::new(format!(
            "packaged OCI {kind} path is missing or empty"
        )));
    }

    if !path.is_absolute() {
        return Err(OciSetupDiagnostic::new(format!(
            "packaged OCI {kind} path must be absolute and package-resolved under {PACKAGED_NIX_STORE_PREFIX}"
        )));
    }

    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
    {
        return Err(OciSetupDiagnostic::new(format!(
            "packaged OCI {kind} path must not contain traversal components"
        )));
    }

    Ok(())
}

/// Resolve the wrapper-provided bundle and runtime paths and launch with them.
fn prepare_embedded_oci_gateway_from_env_values(
    values: EmbeddedOciGatewayEnvValues<'_>,
    launch: impl FnOnce(
        EmbeddedOciGatewayInputs<'_>,
    ) -> StdResult<GatewayLaunchOutcome, OciSetupDiagnostic>,
) -> StdResult<GatewayLaunchOutcome, OciSetupDiagnostic> {
    let bundle_path = values.bundle_path.ok_or_else(|| {
        OciSetupDiagnostic::new("AR_GATEWAY_EMBEDDED_OCI_BUNDLE_PATH is required")
    })?;
    let runtime_path = values.runtime_path.ok_or_else(|| {
        OciSetupDiagnostic::new("AR_GATEWAY_EMBEDDED_OCI_RUNTIME_PATH is required")
    })?;

    prepare_embedded_oci_gateway_with_inputs(
        EmbeddedOciGatewayInputs {
            bundle_path: Path::new(bundle_path),
            runtime_path: Path::new(runtime_path),
        },
        launch,
    )
}

/// Read an environment value for OCI setup, reporting invalid Unicode.
fn read_env_var_for_oci(name: &str) -> StdResult<Option<String>, OciSetupDiagnostic> {
    match env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => Err(OciSetupDiagnostic::new(format!(
            "{name} contains invalid Unicode and cannot be used for embedded OCI setup"
        ))),
    }
}

/// Build the inner gateway environment from defaults and allowed outer values.
fn inner_gateway_process_env_from_lookup(
    mut lookup: impl FnMut(&str) -> StdResult<Option<String>, OciSetupDiagnostic>,
) -> StdResult<Vec<(String, String)>, OciSetupDiagnostic> {
    let mut process_env = STATIC_INNER_GATEWAY_ENV
        .iter()
        .map(|&(name, value)| (name.to_owned(), value.to_owned()))
        .collect::<Vec<_>>();

    let mut staged = Vec::new();
    for name in INNER_GATEWAY_ENV_ALLOWLIST {
        let configured_value = lookup(name)?.filter(|value| !value.trim().is_empty());
        if let Some(value) = configured_value {
            staged.push(*name);
            set_process_env_entry(&mut process_env, name, value);
        }
    }

    let is_staged = |name: &str| staged.contains(&name);
    let github_requested = REQUIRED_GITHUB_INNER_GATEWAY_ENV
        .iter()
        .any(|name| is_staged(name));
    let forgejo_requested =
        is_staged("FORGEJO_BASE_URL") || is_staged("AR_FORGEJO_TOKEN") || !github_requested;
    let mut required: Vec<&str> = REQUIRED_INNER_GATEWAY_ENV.to_vec();
    if forgejo_requested {
        required.extend_from_slice(REQUIRED_FORGEJO_INNER_GATEWAY_ENV);
    }
    if github_requested {
        required.extend_from_slice(REQUIRED_GITHUB_INNER_GATEWAY_ENV);
    }
    if let Some(name) = INNER_GATEWAY_ENV_ALLOWLIST
        .iter()
        .find(|name| required.contains(name) && !is_staged(name))
    {
        return Err(OciSetupDiagnostic::new(format!(
            "{name} is required for staged OCI inner gateway config"
        )));
    }

    set_process_env_entry(
        &mut process_env,
        "AR_GATEWAY_EXTERNAL_ISOLATION",
        "container".to_owned(),
    );

    Ok(process_env)
}

/// Update an existing environment entry or append it if absent.
fn set_process_env_entry(process_env: &mut Vec<(String, String)>, name: &str, value: String) {
    if let Some(&mut (_, ref mut existing_value)) =
        process_env.iter_mut().find(|entry| entry.0 == name)
    {
        *existing_value = value;
    } else {
        process_env.push((name.to_owned(), value));
    }
}

/// Set the inner process environment in the staged OCI config.
fn staged_oci_config_with_process_env(
    mut config: serde_json::Value,
    process_env: &[(String, String)],
) -> StdResult<serde_json::Value, OciSetupDiagnostic> {
    let Some(process) = config
        .get_mut("process")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return Err(OciSetupDiagnostic::new(
            "packaged OCI config is missing a process object",
        ));
    };

    process.insert(
        "env".to_owned(),
        serde_json::Value::Array(
            process_env
                .iter()
                .map(|entry| serde_json::Value::String(format!("{}={}", entry.0, entry.1)))
                .collect(),
        ),
    );

    Ok(config)
}

/// Map rootless container IDs to the owner of the newly staged directory.
#[cfg(unix)]
fn staged_oci_config_with_outer_rootless_mapping_ids(
    mut config: serde_json::Value,
    staged_bundle: &Path,
) -> StdResult<serde_json::Value, OciSetupDiagnostic> {
    use std::os::unix::fs::MetadataExt as _;

    let metadata = fs::metadata(staged_bundle).map_err(|error| {
        OciSetupDiagnostic::new(format!(
            "staged OCI bundle metadata could not be read: {}",
            error.kind()
        ))
    })?;

    rewrite_oci_mapping_host_ids(&mut config, "uidMappings", metadata.uid());
    rewrite_oci_mapping_host_ids(&mut config, "gidMappings", metadata.gid());

    Ok(config)
}

/// Report that OCI ID mapping cannot be staged on this platform.
#[cfg(not(unix))]
fn staged_oci_config_with_outer_rootless_mapping_ids(
    _config: serde_json::Value,
    _staged_bundle: &Path,
) -> StdResult<serde_json::Value, OciSetupDiagnostic> {
    Err(OciSetupDiagnostic::new(
        "embedded OCI gateway launcher requires Unix rootless mapping staging",
    ))
}

/// Replace host IDs in the named mapping array when it is present.
fn rewrite_oci_mapping_host_ids(config: &mut serde_json::Value, mapping_name: &str, host_id: u32) {
    if let Some(mappings) = config
        .get_mut("linux")
        .and_then(|linux| linux.get_mut(mapping_name))
        .and_then(serde_json::Value::as_array_mut)
    {
        for mapping in mappings {
            if let Some(mapping_object) = mapping.as_object_mut() {
                mapping_object.insert("hostID".to_owned(), serde_json::Value::from(host_id));
            }
        }
    }
}

/// Prepare an isolated bundle at the specified stage path.
fn stage_embedded_oci_gateway_bundle_at_path(
    packaged_bundle: &Path,
    staged_bundle: &Path,
    process_env: &[(String, String)],
) -> StdResult<PathBuf, OciSetupDiagnostic> {
    stage_embedded_oci_gateway_bundle_at_path_with_config_writer(
        packaged_bundle,
        staged_bundle,
        process_env,
        |path, contents| fs::write(path, contents),
    )
}

/// Prepare an isolated bundle using the supplied writer for its config.
#[expect(
    clippy::create_dir,
    reason = "Staging must fail if the bundle directory already exists or its parent is missing"
)]
fn stage_embedded_oci_gateway_bundle_at_path_with_config_writer(
    packaged_bundle: &Path,
    staged_bundle: &Path,
    process_env: &[(String, String)],
    config_writer: impl FnOnce(&Path, Vec<u8>) -> io::Result<()>,
) -> StdResult<PathBuf, OciSetupDiagnostic> {
    let packaged_rootfs = packaged_bundle.join("rootfs");
    if !packaged_rootfs.is_dir() {
        return Err(OciSetupDiagnostic::new(
            "packaged OCI bundle rootfs is missing",
        ));
    }

    fs::create_dir(staged_bundle).map_err(|error| {
        OciSetupDiagnostic::new(format!(
            "staged OCI bundle directory could not be created: {}",
            error.kind()
        ))
    })?;
    let stage_result = (|| {
        restrict_stage_directory(staged_bundle)?;
        link_packaged_rootfs(&packaged_rootfs, &staged_bundle.join("rootfs"))?;

        let packaged_config =
            fs::read_to_string(packaged_bundle.join("config.json")).map_err(|error| {
                OciSetupDiagnostic::new(format!(
                    "packaged OCI config could not be read: {}",
                    error.kind()
                ))
            })?;
        let config = serde_json::from_str::<serde_json::Value>(&packaged_config)
            .map_err(|_error| OciSetupDiagnostic::new("packaged OCI config could not be parsed"))?;
        let config_with_env = staged_oci_config_with_process_env(config, process_env)?;
        let mapped_config =
            staged_oci_config_with_outer_rootless_mapping_ids(config_with_env, staged_bundle)?;
        let config_bytes = serde_json::to_vec_pretty(&mapped_config).map_err(|_error| {
            OciSetupDiagnostic::new("staged OCI config could not be serialized")
        })?;

        config_writer(&staged_bundle.join("config.json"), config_bytes).map_err(|error| {
            OciSetupDiagnostic::new(format!(
                "staged OCI config could not be written: {}",
                error.kind()
            ))
        })?;

        Ok::<(), OciSetupDiagnostic>(())
    })();

    if let Err(diagnostic) = stage_result {
        if let Err(error) = remove_staged_oci_bundle(staged_bundle) {
            tracing::warn!(
                error_kind = ?error.kind(),
                "failed to clean staged OCI bundle after setup failure"
            );
        }
        return Err(diagnostic);
    }

    Ok(staged_bundle.to_path_buf())
}

/// Limit access to the stage directory to its owner.
#[cfg(unix)]
fn restrict_stage_directory(path: &Path) -> StdResult<(), OciSetupDiagnostic> {
    use std::os::unix::fs::PermissionsExt as _;

    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|error| {
        OciSetupDiagnostic::new(format!(
            "staged OCI bundle permissions could not be restricted: {}",
            error.kind()
        ))
    })
}

/// Report that the launcher cannot set Unix staging permissions on this platform.
#[cfg(not(unix))]
fn restrict_stage_directory(_path: &Path) -> StdResult<(), OciSetupDiagnostic> {
    Err(OciSetupDiagnostic::new(
        "embedded OCI gateway launcher requires Unix staging permissions",
    ))
}

/// Materialize the packaged root filesystem in the stage directory.
#[cfg(unix)]
#[expect(
    clippy::create_dir,
    reason = "The staged bundle already exists; materialize a new rootfs and reject an existing destination"
)]
fn link_packaged_rootfs(source: &Path, destination: &Path) -> StdResult<(), OciSetupDiagnostic> {
    fs::create_dir(destination).map_err(|error| {
        OciSetupDiagnostic::new(format!(
            "packaged OCI rootfs could not be materialized into staged bundle: {}",
            error.kind()
        ))
    })?;
    copy_packaged_rootfs_contents(source, destination)?;
    copy_directory_permissions(source, destination)
}

/// Recursively copy the contents of the packaged root filesystem.
#[cfg(unix)]
#[expect(
    clippy::create_dir,
    reason = "Copy one level at a time and fail if a child directory already exists"
)]
fn copy_packaged_rootfs_contents(
    source: &Path,
    destination: &Path,
) -> StdResult<(), OciSetupDiagnostic> {
    let entries = fs::read_dir(source).map_err(|error| {
        OciSetupDiagnostic::new(format!(
            "packaged OCI rootfs could not be materialized into staged bundle: {}",
            error.kind()
        ))
    })?;

    for entry_result in entries {
        let entry = entry_result.map_err(|error| {
            OciSetupDiagnostic::new(format!(
                "packaged OCI rootfs could not be materialized into staged bundle: {}",
                error.kind()
            ))
        })?;
        let source_path = entry.path();
        let destination_path = destination.join(entry.file_name());
        let file_type = entry.file_type().map_err(|error| {
            OciSetupDiagnostic::new(format!(
                "packaged OCI rootfs could not be materialized into staged bundle: {}",
                error.kind()
            ))
        })?;

        if file_type.is_dir() {
            fs::create_dir(&destination_path).map_err(|error| {
                OciSetupDiagnostic::new(format!(
                    "packaged OCI rootfs could not be materialized into staged bundle: {}",
                    error.kind()
                ))
            })?;
            copy_packaged_rootfs_contents(&source_path, &destination_path)?;
            copy_directory_permissions(&source_path, &destination_path)?;
        } else if file_type.is_symlink() {
            let target = fs::read_link(&source_path).map_err(|error| {
                OciSetupDiagnostic::new(format!(
                    "packaged OCI rootfs could not be materialized into staged bundle: {}",
                    error.kind()
                ))
            })?;
            symlink(target, &destination_path).map_err(|error| {
                OciSetupDiagnostic::new(format!(
                    "packaged OCI rootfs could not be materialized into staged bundle: {}",
                    error.kind()
                ))
            })?;
        } else {
            fs::copy(&source_path, &destination_path).map_err(|error| {
                OciSetupDiagnostic::new(format!(
                    "packaged OCI rootfs could not be materialized into staged bundle: {}",
                    error.kind()
                ))
            })?;
        }
    }

    Ok(())
}

/// Apply the packaged directory permissions to the staged copy.
#[cfg(unix)]
fn copy_directory_permissions(
    source: &Path,
    destination: &Path,
) -> StdResult<(), OciSetupDiagnostic> {
    let permissions = fs::metadata(source)
        .map_err(|error| {
            OciSetupDiagnostic::new(format!(
                "packaged OCI rootfs permissions could not be read: {}",
                error.kind()
            ))
        })?
        .permissions();

    fs::set_permissions(destination, permissions).map_err(|error| {
        OciSetupDiagnostic::new(format!(
            "packaged OCI rootfs permissions could not be materialized into staged bundle: {}",
            error.kind()
        ))
    })
}

/// Report that the launcher cannot stage a root filesystem on this platform.
#[cfg(not(unix))]
fn link_packaged_rootfs(_source: &Path, _destination: &Path) -> StdResult<(), OciSetupDiagnostic> {
    Err(OciSetupDiagnostic::new(
        "embedded OCI gateway launcher requires Unix rootfs staging",
    ))
}

/// Construct a per-launch path for staging the OCI bundle.
fn unique_oci_stage_bundle_path() -> PathBuf {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());

    env::temp_dir().join(format!(
        "auto-review-oci-bundle-{}-{timestamp}",
        process::id()
    ))
}

/// Construct a distinct runtime container identifier for this launch.
fn unique_packaged_oci_container_id() -> PathBuf {
    static LAUNCH_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    let sequence = LAUNCH_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let launch_entropy = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    PathBuf::from(format!(
        "auto-review-gateway-{}-{launch_entropy}-{sequence}",
        process::id()
    ))
}

/// Stage the OCI bundle at a newly generated path.
fn stage_embedded_oci_gateway_bundle(
    packaged_bundle: &Path,
    process_env: &[(String, String)],
) -> StdResult<PathBuf, OciSetupDiagnostic> {
    stage_embedded_oci_gateway_bundle_at_path(
        packaged_bundle,
        &unique_oci_stage_bundle_path(),
        process_env,
    )
}

/// Build the runtime invocation for the staged bundle.
fn build_packaged_oci_runtime_command(
    runtime_path: &Path,
    bundle_path: &Path,
) -> PackagedOciRuntimeCommand {
    PackagedOciRuntimeCommand {
        program: runtime_path.to_path_buf(),
        args: vec![
            PathBuf::from("run"),
            PathBuf::from("--bundle"),
            bundle_path.to_path_buf(),
            unique_packaged_oci_container_id(),
        ],
        clear_ambient_env: true,
        env: oci_runtime_env_from_outer_process(),
    }
}

/// Collect outer environment entries needed by the OCI runtime.
fn oci_runtime_env_from_outer_process() -> Vec<(String, String)> {
    OCI_RUNTIME_ENV_ALLOWLIST
        .iter()
        .filter_map(|name| {
            env::var(name)
                .ok()
                .filter(|value| !value.trim().is_empty())
                .map(|value| ((*name).to_owned(), value))
        })
        .collect()
}

/// Stage and run the packaged gateway using the supplied executor.
fn execute_packaged_oci_runtime_with_executor(
    inputs: EmbeddedOciGatewayInputs<'_>,
    executor: impl FnOnce(PackagedOciRuntimeCommand) -> StdResult<(), OciSetupDiagnostic>,
) -> StdResult<GatewayLaunchOutcome, OciSetupDiagnostic> {
    executor(build_packaged_oci_runtime_command(
        inputs.runtime_path,
        inputs.bundle_path,
    ))
    .map_err(|diagnostic| {
        OciSetupDiagnostic::new(format!(
            "packaged OCI runtime failed while starting the inner gateway: {}",
            diagnostic.public_detail()
        ))
    })?;

    Ok(GatewayLaunchOutcome::OuterLauncherFinished)
}

/// Run the staged bundle and remove it when the executor returns.
fn execute_packaged_oci_runtime_with_staged_bundle(
    inputs: EmbeddedOciGatewayInputs<'_>,
    process_env: &[(String, String)],
    executor: impl FnOnce(PackagedOciRuntimeCommand) -> StdResult<(), OciSetupDiagnostic>,
) -> StdResult<GatewayLaunchOutcome, OciSetupDiagnostic> {
    let staged_bundle = stage_embedded_oci_gateway_bundle(inputs.bundle_path, process_env)?;
    let outcome = execute_packaged_oci_runtime_with_executor(
        EmbeddedOciGatewayInputs {
            bundle_path: &staged_bundle,
            runtime_path: inputs.runtime_path,
        },
        executor,
    );

    if let Err(error) = remove_staged_oci_bundle(&staged_bundle) {
        tracing::warn!(
            error = %error.kind(),
            "staged OCI bundle cleanup failed after runtime exit"
        );
    }

    outcome
}

/// Restore owner access before removing the staged bundle.
#[cfg(unix)]
fn remove_staged_oci_bundle(path: &Path) -> io::Result<()> {
    make_directory_tree_owner_accessible(path)?;
    fs::remove_dir_all(path)
}

/// Restore owner access to directories so bundle cleanup can traverse them.
#[cfg(unix)]
fn make_directory_tree_owner_accessible(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_dir() {
        return Ok(());
    }

    let mut permissions = metadata.permissions();
    permissions.set_mode(permissions.mode() | 0o700);
    fs::set_permissions(path, permissions)?;

    for entry in fs::read_dir(path)? {
        make_directory_tree_owner_accessible(&entry?.path())?;
    }

    Ok(())
}

/// Remove the staged bundle on non-Unix platforms.
#[cfg(not(unix))]
fn remove_staged_oci_bundle(path: &Path) -> io::Result<()> {
    fs::remove_dir_all(path)
}

/// Run the prepared command and require the runtime to exit successfully.
fn run_packaged_oci_runtime_command(
    command: PackagedOciRuntimeCommand,
) -> StdResult<(), OciSetupDiagnostic> {
    let mut process = ProcessCommand::new(&command.program);
    process.args(&command.args);

    if command.clear_ambient_env {
        process.env_clear();
    }
    process.envs(command.env);

    let status = process.status().map_err(|error| {
        OciSetupDiagnostic::new(format!(
            "packaged OCI runtime could not be started: {}",
            error.kind()
        ))
    })?;

    if status.success() {
        Ok(())
    } else {
        Err(OciSetupDiagnostic::new(format!(
            "packaged OCI runtime exited before starting the inner gateway: {status}"
        )))
    }
}

/// Resolve OCI launcher paths and run the packaged gateway.
fn prepare_embedded_oci_gateway() -> StdResult<GatewayLaunchOutcome, OciSetupDiagnostic> {
    let bundle_path = read_env_var_for_oci("AR_GATEWAY_EMBEDDED_OCI_BUNDLE_PATH")?;
    let runtime_path = read_env_var_for_oci("AR_GATEWAY_EMBEDDED_OCI_RUNTIME_PATH")?;
    let process_env = inner_gateway_process_env_from_lookup(read_env_var_for_oci)?;

    prepare_embedded_oci_gateway_from_env_values(
        EmbeddedOciGatewayEnvValues {
            bundle_path: bundle_path.as_deref(),
            runtime_path: runtime_path.as_deref(),
        },
        |inputs| {
            execute_packaged_oci_runtime_with_staged_bundle(
                inputs,
                &process_env,
                run_packaged_oci_runtime_command,
            )
        },
    )
}

/// Resolve Forgejo bot identity overrides and defaults.
fn resolve_bot_identity(values: BotIdentityEnvValues<'_>) -> Result<EffectiveBotIdentity> {
    let bot_login = match values.login {
        Some(login) if login.trim().is_empty() => {
            anyhow::bail!(
                "AR_BOT_LOGIN is set to an empty/whitespace value; \
                 unset it to take the default (`auto-review`) or set \
                 the bot's actual Forgejo login"
            );
        }
        Some(login) => login.to_owned(),
        None => "auto-review".to_owned(),
    };
    let bot_name = match values.name {
        Some(name) if name.trim().is_empty() => {
            anyhow::bail!(
                "AR_BOT_NAME is set to an empty/whitespace value; \
                 unset it to inherit AR_BOT_LOGIN or set the @-handle \
                 users mention"
            );
        }
        Some(name) => name.to_owned(),
        None => bot_login.clone(),
    };

    Ok(EffectiveBotIdentity {
        login: bot_login,
        name: bot_name,
    })
}

/// Resolve the startup bot identity and build the gateway's Forgejo client
/// seeded with it, so `AR_BOT_LOGIN` (or its default) wins over a
/// `GET /user` lookup.
fn startup_bot_identity_and_forgejo_host(
    identity_env: BotIdentityEnvValues<'_>,
    forgejo_config: Option<&ForgejoStartupConfig>,
) -> Result<(EffectiveBotIdentity, Option<Arc<ForgejoClient>>)> {
    let identity = resolve_bot_identity(identity_env)?;
    let forgejo = forgejo_config
        .map(|config| {
            ForgejoClient::new(&config.base_url, &config.token)
                .context("forgejo client")
                .map(|client| Arc::new(client.with_bot_login(identity.login.clone())))
        })
        .transpose()?;
    Ok((identity, forgejo))
}

/// Build the gateway's long-lived GitHub App host, seeded with the startup
/// bot login so `GITHUB_BOT_LOGIN` (or the `GET /app` slug already fetched)
/// is reused instead of looked up again.
fn github_review_host(client: ar_github::Client, bot_login: &str) -> Arc<ar_github::AppReviewHost> {
    Arc::new(ar_github::AppReviewHost::new(client).with_bot_login(bot_login))
}

/// Resolve the GitHub App's comment login (`<slug>[bot]`) and the mention
/// handle users type. Explicit `GITHUB_BOT_LOGIN` / `GITHUB_BOT_NAME`
/// override what `GET /app` reports.
fn resolve_github_bot_identity(
    login_override: Option<&str>,
    name_override: Option<&str>,
    app_info: Option<&ar_github::AppInfo>,
) -> Result<EffectiveBotIdentity> {
    let login = match (login_override, app_info) {
        (Some(login), _) => login.trim().to_owned(),
        (None, Some(app)) => app.bot_login(),
        (None, None) => anyhow::bail!("GITHUB_BOT_LOGIN is required when GET /app is skipped"),
    };
    let name = match (name_override, app_info) {
        (Some(name), _) => name.trim().trim_start_matches('@').to_owned(),
        (None, Some(app)) => app.slug.clone(),
        (None, None) => login.trim_end_matches("[bot]").to_owned(),
    };
    if login.is_empty() || name.is_empty() {
        anyhow::bail!("GITHUB_BOT_LOGIN and GITHUB_BOT_NAME must not be empty");
    }
    Ok(EffectiveBotIdentity { login, name })
}

/// Start the gateway using the process environment and run until shutdown.
///
/// # Errors
/// Returns an error if launcher setup, gateway configuration, dependency
/// initialization, listener binding, or serving fails.
#[inline]
#[expect(
    clippy::cognitive_complexity,
    clippy::too_many_lines,
    reason = "Keep startup resource creation, provider wiring, and shutdown in their existing order"
)]
pub async fn run_from_env(options: StartupOptions) -> Result<()> {
    let _subscriber_init = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,ar_gateway=debug")),
        )
        .try_init()
        .ok();

    let bare_env = env::var("AR_GATEWAY_BARE").ok();
    let external_isolation_env = env::var("AR_GATEWAY_EXTERNAL_ISOLATION").ok();
    let launch_outcome = select_gateway_launcher_for_startup_options(
        options,
        GatewayLauncherEnvValues {
            bare: bare_env.as_deref(),
            external_isolation: external_isolation_env.as_deref(),
        },
        prepare_embedded_oci_gateway,
    )?;

    if matches!(launch_outcome, GatewayLaunchOutcome::OuterLauncherFinished) {
        return Ok(());
    }

    let findings_override = match env::var("AR_FINDINGS_DB") {
        Ok(path) => Some(path),
        Err(env::VarError::NotPresent) => None,
        Err(env::VarError::NotUnicode(_)) => {
            anyhow::bail!("AR_FINDINGS_DB must contain valid Unicode")
        }
    };
    let bind_env = env::var("AR_GATEWAY_BIND").ok();
    let webhook_secret_env = env::var("WEBHOOK_SECRET").ok();
    let forgejo_base_env = env::var("FORGEJO_BASE_URL").ok();
    let forgejo_token_env = read_non_empty_env("AR_FORGEJO_TOKEN");
    let llm_base_env = env::var("LLM_BASE_URL").ok();
    let reasoning_model_env = env::var("LLM_REASONING_MODEL").ok();
    let github_app_id_env = read_non_empty_env("GITHUB_APP_ID");
    let github_private_key_env = read_non_empty_env("GITHUB_APP_PRIVATE_KEY");
    let github_webhook_secret_env = read_non_empty_env("GITHUB_WEBHOOK_SECRET");
    let github_api_url_env = read_non_empty_env("GITHUB_API_URL");
    let startup_config = GatewayStartupConfig::from_env_values(GatewayStartupEnvValues {
        bind: bind_env.as_deref(),
        webhook_secret: webhook_secret_env.as_deref(),
        forgejo_base_url: forgejo_base_env.as_deref(),
        ar_forgejo_token: forgejo_token_env.as_deref(),
        llm_base_url: llm_base_env.as_deref(),
        llm_reasoning_model: reasoning_model_env.as_deref(),
        github: GitHubStartupEnvValues {
            app_id: github_app_id_env.as_deref(),
            private_key: github_private_key_env.as_deref(),
            webhook_secret: github_webhook_secret_env.as_deref(),
            api_url: github_api_url_env.as_deref(),
        },
    })?;

    // git is required for the workspace clone phase. Probe up
    // front so a missing-git deploy surfaces in the first log
    // scrape rather than the first failed review's opaque
    // "No such file or directory" io error. Don't bail — the
    // gateway should still serve /healthz and /metrics for
    // operators investigating; reviews just fail loudly per-PR.
    match AsyncCommand::new("git").arg("--version").output().await {
        Ok(out) if out.status.success() => {
            log_git_version(&String::from_utf8_lossy(&out.stdout));
        }
        Ok(out) => {
            tracing::warn!(
                status = %out.status,
                "git --version exited non-zero; reviews will fail at the clone phase"
            );
        }
        Err(error) => {
            tracing::warn!(
                error = %error,
                "git not found in PATH; every review will fail at prepare_workspace. \
                 Install git or add it to PATH."
            );
        }
    }

    // Webhook docs for both forges recommend a strong random secret;
    // HMAC-SHA256 with a short shared key is brute-forceable. Warn at
    // startup rather than at first verify so operators see this in
    // their first log scrape, not a production failure window.
    for (name, configured_secret) in [
        (
            "WEBHOOK_SECRET",
            startup_config
                .forgejo
                .as_ref()
                .map(|config| &config.webhook_secret),
        ),
        (
            "GITHUB_WEBHOOK_SECRET",
            startup_config
                .github
                .as_ref()
                .map(|config| &config.webhook_secret),
        ),
    ] {
        if let Some(secret) = configured_secret.filter(|candidate| candidate.len() < 16) {
            tracing::warn!(
                env = name,
                length = secret.len(),
                "webhook secret is shorter than 16 bytes; HMAC verification \
                 will work but the secret is weakly resistant to brute-force \
                 attack. Recommend 32+ random bytes (e.g. `openssl rand -hex 32`)"
            );
        }
    }
    let forgejo_config = startup_config.forgejo;
    let github_config = startup_config.github;
    let llm_base = startup_config.llm_base_url;
    let llm_api_key = env::var("LLM_API_KEY").ok();
    let reasoning_model = startup_config.llm_reasoning_model;

    // Bot identity: read once and validate up-front so the poller
    // and the chat handler see the same values. AR_BOT_LOGIN gates
    // self-loop detection (`is_bot_self`); an empty value would
    // never match any Forgejo sender and the bot would reply to
    // its own comments — a real loop bomb. AR_BOT_NAME is the
    // mention parser's `@<name>` token; an empty value would match
    // every `@` and fire on every PR thread mention, also bad.
    let bot_login_env = env::var("AR_BOT_LOGIN").ok();
    let bot_name_env = env::var("AR_BOT_NAME").ok();
    let (bot_identity, forgejo_host) = startup_bot_identity_and_forgejo_host(
        BotIdentityEnvValues {
            login: bot_login_env.as_deref(),
            name: bot_name_env.as_deref(),
        },
        forgejo_config.as_ref(),
    )?;
    let bot_login = bot_identity.login;
    let bot_name = bot_identity.name;

    // Read once and applied to every tier: OpenAI reasoning models
    // reject any non-default temperature, so operators pointing at them
    // set LLM_OMIT_TEMPERATURE=true.
    let omit_temperature =
        parse_llm_omit_temperature(read_non_empty_env("LLM_OMIT_TEMPERATURE").as_deref())?;
    if omit_temperature {
        tracing::info!("LLM_OMIT_TEMPERATURE set; chat requests omit temperature");
    }

    let reasoning_provider = Arc::new(
        OpenAiProvider::new(&llm_base, llm_api_key.as_deref(), &reasoning_model)
            .context("reasoning LLM provider")?
            .with_omit_temperature(omit_temperature),
    );
    let mut router = LlmRouter::new().with(ModelTier::Reasoning, reasoning_provider);

    // Optional Embedding tier — when configured, the orchestrator
    // builds a RAG context from the cloned workspace and injects
    // it into the LLM prompt. Reuses LLM_BASE_URL + LLM_API_KEY by
    // default; override with LLM_EMBEDDING_BASE_URL / _API_KEY when
    // your embedder lives on a different endpoint.
    if let Some(embedding_model) = read_non_empty_env("LLM_EMBEDDING_MODEL") {
        let embed_base =
            read_non_empty_env("LLM_EMBEDDING_BASE_URL").unwrap_or_else(|| llm_base.clone());
        let embed_key = read_non_empty_env("LLM_EMBEDDING_API_KEY").or_else(|| llm_api_key.clone());
        let mut provider = OpenAiProvider::new(&embed_base, embed_key.as_deref(), &embedding_model)
            .context("embedding LLM provider")?;
        provider = provider
            .with_embedding_model(&embedding_model)
            .with_omit_temperature(omit_temperature);
        // For Ollama-backed embedders, explicitly send options.num_ctx
        // so a bigger byte cap doesn't get silently truncated by the
        // server's default 2048. Ignored by hosted OpenAI.
        if let Some(num_ctx) = parse_env::<u32>("AR_EMBED_NUM_CTX") {
            provider = provider.with_embed_num_ctx(num_ctx);
            tracing::info!(num_ctx, "embedding num_ctx override enabled");
        }
        let embedding_provider = Arc::new(provider);
        router = router.with(ModelTier::Embedding, embedding_provider);
        tracing::info!(model = %embedding_model, "embedding tier configured; RAG enabled");
    } else {
        tracing::info!("LLM_EMBEDDING_MODEL not set; RAG disabled");
    }

    router = with_cheap_tier(router, &llm_base, llm_api_key.as_deref(), omit_temperature)?;

    // Optional process-wide cap on simultaneous LLM provider calls.
    // Applied before the router is shared so every dispatcher and chat
    // clone draws from the same semaphore.
    if let Some(max) = parse_env::<usize>("AR_LLM_MAX_INFLIGHT") {
        router = router.with_inflight_limit(max);
        tracing::info!(max, "LLM in-flight request cap enabled (per process)");
    }

    let llm_router = Arc::new(router);

    // Single shared learnings store: writes from the chat handler
    // (remember/forget) become visible to RAG retrieval in subsequent
    // reviews. Persistent SQLite by default (at the per-store XDG path);
    // operators opt out with `AR_LEARNINGS_DB=:memory:` or override
    // the path with `AR_LEARNINGS_DB=/path/to/learnings.db`.
    let learnings_backing = resolve_db_backing(
        env::var("AR_LEARNINGS_DB").ok().as_deref(),
        &default_state_path("learnings.db"),
    );
    let (learnings, learnings_info): (Arc<dyn LearningsStore>, _) = match learnings_backing {
        DbBacking::Sqlite(path) => {
            ensure_parent_dir(&path).with_context(|| {
                format!("create parent dir for learnings db at {}", path.display())
            })?;
            let store = SqliteLearningsStore::open(&path)
                .await
                .with_context(|| format!("open learnings db at {}", path.display()))?;
            tracing::info!(path = %path.display(), "learnings store: SQLite (persistent)");
            (Arc::new(store), format!("sqlite:{}", path.display()))
        }
        DbBacking::InMemory => {
            tracing::info!("learnings store: in-memory (AR_LEARNINGS_DB=:memory: opt-out)");
            (
                Arc::new(InMemoryLearningsStore::new()),
                "in-memory".to_owned(),
            )
        }
    };
    warn_on_unscoped_learnings(learnings.as_ref()).await;

    // Shared review history. Both the orchestrator's incremental-
    // review dedup AND the chat poller need to enumerate the PRs
    // we've reviewed; constructing one Arc and threading it through
    // both keeps them consistent. Persistent SQLite by default;
    // `AR_HISTORY_DB=:memory:` opts out (every restart triggers a
    // fresh full review on the next webhook for any open PR).
    let history_backing = resolve_db_backing(
        env::var("AR_HISTORY_DB").ok().as_deref(),
        &default_state_path("history.db"),
    );
    let (history, history_info, history_path): (Arc<dyn ReviewHistory>, _, _) =
        match history_backing {
            DbBacking::Sqlite(path) => {
                ensure_parent_dir(&path).with_context(|| {
                    format!("create parent dir for history db at {}", path.display())
                })?;
                let store = SqliteReviewHistory::open(&path)
                    .await
                    .with_context(|| format!("open history db at {}", path.display()))?;
                tracing::info!(path = %path.display(), "review history: SQLite (persistent)");
                (Arc::new(store), format!("sqlite:{}", path.display()), path)
            }
            DbBacking::InMemory => {
                tracing::info!("review history: in-memory (AR_HISTORY_DB=:memory: opt-out)");
                (
                    Arc::new(InMemoryReviewHistory::new()),
                    "in-memory".to_owned(),
                    PathBuf::from(":memory:"),
                )
            }
        };

    let findings: Arc<dyn ar_index::FindingStore> =
        match ar_index::resolve_findings_path(&history_path, findings_override.as_deref()) {
            Some(path) => {
                ensure_parent_dir(&path)?;
                Arc::new(
                    ar_index::SqliteFindingStore::open(&path)
                        .await
                        .with_context(|| format!("open findings db at {}", path.display()))?,
                )
            }
            None => Arc::new(ar_index::InMemoryFindingStore::new().await?),
        };

    // Shared symbol-embedding store. Persistent SQLite by default
    // so symbol embeddings survive across reviews (and across gateway
    // restarts). `AR_VECTOR_DB=:memory:` opts out — useful for tests
    // and ephemeral previews where re-embedding on each review is
    // acceptable. The wins matter most for the slow local Ollama
    // embedder; hosted OpenAI is fast enough that operators may not
    // bother with persistence.
    let vector_backing = resolve_db_backing(
        env::var("AR_VECTOR_DB").ok().as_deref(),
        &default_state_path("vector.db"),
    );
    let (vector_store, vector_info): (Arc<dyn VectorStore>, _) = match vector_backing {
        DbBacking::Sqlite(path) => {
            ensure_parent_dir(&path).with_context(|| {
                format!("create parent dir for vector db at {}", path.display())
            })?;
            let store = SqliteVectorStore::open(&path)
                .await
                .with_context(|| format!("open vector db at {}", path.display()))?;
            tracing::info!(path = %path.display(), "vector store: SQLite (persistent)");
            (Arc::new(store), format!("sqlite:{}", path.display()))
        }
        DbBacking::InMemory => {
            tracing::info!("vector store: in-memory (AR_VECTOR_DB=:memory: opt-out)");
            (Arc::new(InMemoryVectorStore::new()), "in-memory".to_owned())
        }
    };

    // Webhook delivery dedup. Persistent SQLite by default; operators
    // opt out of persistence with `AR_DEDUP_DB=:memory:` (in-memory
    // LRU bounded by `AR_DEDUP_CAPACITY`, default 256), or disable
    // dedup entirely with `AR_DEDUP_CAPACITY=0` (mostly for tests
    // that want every well-signed delivery dispatched). Computed
    // upfront so the chosen backing lands in /info alongside the
    // others, even though the actual `with_webhook_dedup` call
    // happens further down once `state` exists.
    let dedup_capacity = parse_env::<usize>("AR_DEDUP_CAPACITY").unwrap_or(256);
    let dedup_backing = resolve_db_backing(
        env::var("AR_DEDUP_DB").ok().as_deref(),
        &default_state_path("dedup.db"),
    );
    // Native review inventory progress shares the backing path but cannot be
    // disabled or evicted with the transport-delivery dedup cache.
    let submission_store = if forgejo_host.is_some() {
        #[expect(
            clippy::pattern_type_mismatch,
            reason = "borrow the database path without consuming the backing"
        )]
        let path = match &dedup_backing {
            DbBacking::Sqlite(path) => {
                ensure_parent_dir(path).with_context(|| {
                    format!("create parent dir for dedup db at {}", path.display())
                })?;
                Some(path.as_path())
            }
            DbBacking::InMemory => None,
        };
        Some(
            Submissions::open(path)
                .await
                .context("open Forgejo submission progress")?,
        )
    } else {
        None
    };
    let (dedup_store, dedup_info): (Option<Arc<dyn DeliveryDedup>>, String) = if dedup_capacity == 0
    {
        tracing::info!("webhook delivery dedup: disabled (AR_DEDUP_CAPACITY=0)");
        (None, "disabled".into())
    } else {
        match dedup_backing {
            DbBacking::Sqlite(path) => {
                ensure_parent_dir(&path).with_context(|| {
                    format!("create parent dir for dedup db at {}", path.display())
                })?;
                let store = SqliteDeliveries::open(&path)
                    .await
                    .with_context(|| format!("open dedup db at {}", path.display()))?;
                tracing::info!(path = %path.display(), "webhook delivery dedup: SQLite (persistent)");
                (Some(Arc::new(store)), format!("sqlite:{}", path.display()))
            }
            DbBacking::InMemory => {
                let store = RecentDeliveries::new(dedup_capacity);
                tracing::info!(
                    capacity = dedup_capacity,
                    "webhook delivery dedup: in-memory LRU (AR_DEDUP_DB=:memory: opt-out)"
                );
                (
                    Some(Arc::new(store)),
                    format!("in-memory(capacity={dedup_capacity})"),
                )
            }
        }
    };

    let metrics = Arc::new(Metrics::new());
    let observer: Arc<dyn ar_orchestrator::ReviewObserver> =
        Arc::new(MetricsObserver::new(Arc::clone(&metrics)));

    // Optional concurrency cap on in-flight reviews, applied to each
    // provider's dispatcher. Without this, a burst of N PRs spawns N
    // tmpdirs + N in-flight LLM calls. For high-traffic instances or
    // expensive cloud LLMs the operator wants a cap; small deployments
    // leave it unset.
    let review_concurrency = parse_env::<usize>("AR_REVIEW_CONCURRENCY");
    if let Some(max) = review_concurrency {
        tracing::info!(max, "review concurrency cap enabled (per provider)");
    }
    let feedback_hint = parse_env::<bool>("AR_FINDING_FEEDBACK_HINT").unwrap_or(true);
    let with_shared_review_state = |builder: SpawningDispatcher| {
        let configured_builder = builder
            .with_finding_feedback_hint(feedback_hint)
            .with_findings(Arc::clone(&findings))
            .with_history(Arc::clone(&history))
            .with_learnings(Arc::clone(&learnings))
            .with_vector_store(Arc::clone(&vector_store))
            .with_observer(Arc::clone(&observer));
        match review_concurrency {
            Some(max) => configured_builder.with_concurrency_limit(max),
            None => configured_builder,
        }
    };

    let forgejo_dispatcher = match (forgejo_host.as_ref(), forgejo_config.as_ref()) {
        (Some(forgejo), Some(config)) => {
            Some(Arc::new(with_shared_review_state(SpawningDispatcher::new(
                Arc::clone(forgejo),
                Arc::clone(&llm_router),
                config.base_url.clone(),
                config.token.clone(),
            ))))
        }
        _ => None,
    };

    // Background poller for inline review-thread `@auto-review`
    // mentions. Forgejo doesn't fire pull_request_review_comment
    // webhooks reliably for thread replies (gitea#26023), so we
    // poll. Disabled when AR_POLL_INTERVAL_SECS=0. GitHub delivers
    // review-comment webhooks reliably, so it needs no poller.
    let poll_interval_secs =
        parse_env::<u64>("AR_POLL_INTERVAL_SECS").unwrap_or(DEFAULT_POLL_INTERVAL.as_secs());
    let chat_comment_cursors: SharedCommentCursors = Arc::new(Mutex::new(HashMap::new()));
    let chat_poller = match (forgejo_host.as_ref(), forgejo_dispatcher.as_ref()) {
        (Some(forgejo), Some(dispatcher)) if poll_interval_secs > 0 => {
            let dispatcher_dyn: Arc<dyn ar_orchestrator::JobDispatcher> =
                Arc::<SpawningDispatcher>::clone(dispatcher);
            let poller = ChatPoller::new(
                Arc::clone(forgejo),
                Arc::clone(&llm_router),
                Arc::clone(&learnings),
                Arc::clone(&history),
                dispatcher_dyn,
                bot_login.clone(),
                bot_name.clone(),
            )
            .with_cursors(Arc::clone(&chat_comment_cursors))
            .with_metrics(Arc::clone(&metrics));
            tracing::info!(
                interval_secs = poll_interval_secs,
                bot_login = %bot_login,
                bot_name = %bot_name,
                "chat poller configured"
            );
            Some(poller)
        }
        (Some(_), _) => {
            tracing::info!("AR_POLL_INTERVAL_SECS=0; chat poller disabled");
            None
        }
        (None, _) => {
            tracing::info!("Forgejo not configured; chat poller disabled");
            None
        }
    };
    let poller_enabled = chat_poller.is_some();

    let github_deps = match github_config.as_ref() {
        Some(config) => {
            let signer =
                ar_github::GitHubAppJwt::from_rsa_pem(config.app_id, config.private_key.as_bytes())
                    .context("GITHUB_APP_PRIVATE_KEY must be the GitHub App's PEM private key")?;
            let client = ar_github::Client::with_app_signer(&config.api_url, signer)
                .context("github client")?;
            let login_override = read_non_empty_env("GITHUB_BOT_LOGIN");
            let name_override = read_non_empty_env("GITHUB_BOT_NAME");
            let app = if login_override.is_some() && name_override.is_some() {
                None
            } else {
                Some(client.get_authenticated_app().await.context(
                    "authenticate as the GitHub App (GET /app); check GITHUB_APP_ID, \
                     GITHUB_APP_PRIVATE_KEY, and GITHUB_API_URL",
                )?)
            };
            let identity = resolve_github_bot_identity(
                login_override.as_deref(),
                name_override.as_deref(),
                app.as_ref(),
            )?;
            let host = github_review_host(client, &identity.login);
            let host_dyn: Arc<dyn ar_forge::ReviewHost> =
                Arc::<ar_github::AppReviewHost>::clone(&host);
            let dispatcher: Arc<dyn ar_orchestrator::JobDispatcher> =
                Arc::new(with_shared_review_state(SpawningDispatcher::new_with_host(
                    host_dyn,
                    Arc::clone(&llm_router),
                    "",
                    "",
                )));
            tracing::info!(
                api_url = %config.api_url,
                bot_login = %identity.login,
                bot_name = %identity.name,
                "GitHub App provider enabled at POST /webhooks/github"
            );
            Some(
                GitHubDeps::new(config.webhook_secret.clone(), host, dispatcher)
                    .with_bot_identity(identity.login, identity.name)
                    .with_chat(GitHubChatDeps {
                        llm: Arc::clone(&llm_router),
                        learnings: Arc::clone(&learnings),
                    }),
            )
        }
        None => None,
    };

    // Wire the readiness probe to the configured repository hosts. The
    // TTL (default 10s) is tuneable via env so operators with aggressive
    // k8s probe schedules can lengthen it to avoid hammering the forge.
    let readiness_ttl =
        Duration::from_secs(parse_env::<u64>("AR_READINESS_TTL_SECS").unwrap_or(10));
    let readiness_probe = match (forgejo_host.as_ref(), github_deps.as_ref()) {
        (Some(forgejo), Some(github)) => Some(
            ReadinessProbe::with_ttl(Arc::clone(forgejo), readiness_ttl)
                .and_github(Arc::clone(&github.host)),
        ),
        (Some(forgejo), None) => Some(ReadinessProbe::with_ttl(Arc::clone(forgejo), readiness_ttl)),
        (None, Some(github)) => Some(ReadinessProbe::github_with_ttl(
            Arc::clone(&github.host),
            readiness_ttl,
        )),
        (None, None) => None,
    }
    .map(Arc::new);
    let runtime_isolation = RuntimeIsolationPostureInfo::from(classify_runtime_isolation_posture(
        RuntimeIsolationPostureInput {
            bare: bare_env.as_deref(),
            external_isolation: external_isolation_env.as_deref(),
            oci_setup_diagnostic: None,
            target_os: env::consts::OS,
        },
    )?);
    tracing::info!(
        kind = runtime_isolation.kind,
        label = %runtime_isolation.label,
        detail = %runtime_isolation.detail,
        "runtime isolation posture classified"
    );

    let mut providers = Vec::new();
    if forgejo_host.is_some() {
        providers.push("forgejo");
    }
    if github_deps.is_some() {
        providers.push("github");
    }

    // Snapshot the runtime config for /info. Read env-var-driven
    // booleans here once rather than threading them through every
    // builder call.
    let info = Arc::new(GatewayInfo {
        name: "auto_review",
        version: env!("CARGO_PKG_VERSION"),
        bot_login: bot_login.clone(),
        bot_name: bot_name.clone(),
        learnings: learnings_info.clone(),
        history: history_info.clone(),
        vector: vector_info.clone(),
        dedup: dedup_info.clone(),
        llm_tiers: {
            let mut tiers = vec!["reasoning"]; // always present (required)
            if read_non_empty_env("LLM_CHEAP_MODEL").is_some() {
                tiers.push("cheap");
            }
            if read_non_empty_env("LLM_EMBEDDING_MODEL").is_some() {
                tiers.push("embedding");
            }
            tiers
        },
        reasoning_model: reasoning_model.clone(),
        poller_enabled,
        readiness_enabled: readiness_probe.is_some(),
        providers,
        runtime_isolation,
    });

    // GitHub-only gateways leave the Forgejo webhook secret empty, which
    // makes `/webhooks/forgejo` answer 404 instead of verifying anything.
    let forgejo_dispatcher_dyn: Arc<dyn ar_orchestrator::JobDispatcher> = match forgejo_dispatcher {
        Some(dispatcher) => dispatcher,
        None => Arc::new(NoOpDispatcher),
    };
    let forgejo_secret = forgejo_config
        .as_ref()
        .map_or_default(|config| config.webhook_secret.clone());
    let mut state = AppState::new(forgejo_secret, forgejo_dispatcher_dyn)
        .with_bot_identity(bot_login, bot_name)
        .with_metrics(metrics)
        .with_chat_comment_cursors(chat_comment_cursors)
        .with_info(info);
    state.findings = Some(Arc::clone(&findings));
    {
        let forgejo = forgejo_host
            .clone()
            .map(|host| -> Arc<dyn ar_forge::ReviewHost> { host });
        let github = github_deps
            .as_ref()
            .map(|deps| -> Arc<dyn ar_forge::ReviewHost> {
                Arc::<ar_github::AppReviewHost>::clone(&deps.host)
            });
        let outcome_router = Arc::clone(&llm_router);
        let (tx, rx) = mpsc::channel(OUTCOME_QUEUE_CAPACITY);
        state.configure_outcomes(parse_env("AR_OUTCOME_EVALUATION"), tx);
        if state.outcomes.is_some() {
            let telemetry = MetricsObserver::new(Arc::clone(&state.metrics));
            tokio::spawn(async move {
                let (gh, fj, store, router_ref) = (&github, &forgejo, &findings, &outcome_router);
                let sink = &telemetry;
                run_outcomes(rx, sink, |key, head, status| async move {
                    let selected = match key.provider.as_str() {
                        "github" => gh.as_deref(),
                        "forgejo" => fj.as_deref(),
                        _ => None,
                    };
                    let Some(host) = selected else {
                        sink.evaluation(EvaluationResult::Failed);
                        return;
                    };
                    if let Err(error) = outcome_judge(router_ref)
                        .with_observer(sink)
                        .evaluate_pr_outcomes(host, store.as_ref(), &key, &head, status)
                        .await
                    {
                        tracing::warn!(?key, %error, "PR outcome evaluation failed");
                    }
                })
                .await;
            });
        }
    }
    if let Some(forgejo) = forgejo_host.as_ref() {
        state = state.with_forgejo(Arc::clone(forgejo)).with_chat(ChatDeps {
            forgejo: Arc::clone(forgejo),
            llm: Arc::clone(&llm_router),
            learnings: Arc::clone(&learnings),
        });
    }
    if let (Some(forgejo), Some(submissions)) = (state.forgejo.as_mut(), submission_store) {
        forgejo.submissions = Arc::new(OnceCell::new_with(Some(submissions)));
    }
    if let Some(readiness) = readiness_probe {
        state = state.with_readiness(readiness);
    }
    if let Some(github) = github_deps {
        state = state.with_github(github);
    }

    if let Some(action_token) = validate_ci_review_token(read_non_empty_env("AR_CI_REVIEW_TOKEN"))?
    {
        state = match forgejo_host.as_ref() {
            Some(forgejo) => state.with_ci_review_endpoint(action_token, Arc::clone(forgejo)),
            None => state.with_ci_review_token(action_token),
        };
        tracing::info!("CI review endpoint enabled at POST /reviews/ci");
    } else {
        tracing::info!("CI review endpoint disabled (AR_CI_REVIEW_TOKEN unset)");
    }

    if let Some(dedup) = dedup_store {
        state = state.with_webhook_dedup(dedup);
    }

    // Single-line summary of the four persistence backings, so an
    // operator can confirm at startup which file the bot opened
    // (or that everything's volatile) without diffing four
    // separate lines above.
    tracing::info!(
        learnings = %learnings_info,
        history = %history_info,
        vector = %vector_info,
        dedup = %dedup_info,
        "persistence backings selected",
    );

    // Optional global webhook throttle (T7 mitigation). Off by
    // default so existing deployments don't suddenly start
    // shedding traffic; operators opt in by setting both env
    // vars. The intended values for a self-host fronting a single
    // Forgejo instance are tens of req/s and a burst around 30 —
    // legitimate Forgejo traffic is well under that.
    let rate_per_sec = parse_env::<u32>("AR_WEBHOOK_RATE_PER_SEC");
    let configured_burst = parse_env::<u32>("AR_WEBHOOK_BURST");
    match (rate_per_sec, configured_burst) {
        (Some(rate), Some(burst)) => {
            let bucket = Arc::new(TokenBucket::new(burst, rate));
            state = state.with_webhook_rate_limit(bucket);
            tracing::info!(rate, burst, "webhook rate limiter enabled");
        }
        // Only one half set — operator probably meant to enable
        // the limiter but missed the partner var. Without this
        // warning the rate limit is silently off and the operator
        // discovers it during an incident.
        (Some(_), None) => {
            tracing::warn!(
                "AR_WEBHOOK_RATE_PER_SEC is set but AR_WEBHOOK_BURST is not; \
                 rate limiter requires both \u{2014} DISABLED. Set both or unset both."
            );
        }
        (None, Some(_)) => {
            tracing::warn!(
                "AR_WEBHOOK_BURST is set but AR_WEBHOOK_RATE_PER_SEC is not; \
                 rate limiter requires both \u{2014} DISABLED. Set both or unset both."
            );
        }
        (None, None) => {} // intentional: no rate limit
    }

    let listener = TcpListener::bind(&startup_config.bind)
        .await
        .with_context(|| format!("bind {}", startup_config.bind))?;
    let submission_recovery = state.forgejo.as_ref().map(|_| {
        let app = state.clone();
        tokio::spawn(async move {
            let mut after = 0;
            loop {
                after = recover_submissions(&app, after).await;
                sleep(Duration::from_secs(30)).await;
            }
        })
    });
    if let Some(poller) = chat_poller {
        poller
            .with_automatic_admission(state.clone())
            .spawn(Duration::from_secs(poll_interval_secs));
    }
    let app = build_router(state);
    let bind = startup_config.bind;
    tracing::info!(%bind, "ar-gateway listening");
    let served = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await;
    if let Some(task) = submission_recovery {
        task.abort();
    }
    served?;
    tracing::info!("graceful shutdown complete");
    Ok(())
}

/// Log once at startup how many legacy learnings have no repository.
/// Those rows predate per-repository scoping and are never retrieved
/// into reviews, so operators need to know they exist to re-teach or
/// remove them (`auto-review learnings list --unscoped`). A failure to
/// count is logged and never stops the gateway.
async fn warn_on_unscoped_learnings(store: &dyn ar_index::LearningsStore) {
    match store.list(ar_index::LearningsFilter::Unscoped).await {
        Ok(unscoped) if unscoped.is_empty() => {}
        Ok(unscoped) => tracing::warn!(
            unscoped_learnings = unscoped.len(),
            "learnings without a repository are excluded from retrieval; \
             list them with `auto-review learnings list --unscoped`"
        ),
        Err(error) => tracing::warn!(
            error = %error,
            "could not count learnings without a repository; continuing startup"
        ),
    }
}

/// Shutdown signal handler. Returns when SIGTERM (Unix) or
/// SIGINT (Ctrl-C, cross-platform) arrives. Used as the
/// `with_graceful_shutdown` argument on `axum::serve` so:
/// - in-flight HTTP responses finish cleanly,
/// - the listener stops accepting new connections immediately,
/// - the process exits 0 once the listener drains.
///
/// Note: review tasks the dispatcher has already `tokio::spawn`-ed
/// continue running after the listener drains, since they're not
/// joined on. The tokio runtime drops them when `main` returns.
/// This is best-effort by design — adding a join set across the
/// dispatcher boundary would mean threading a `CancellationToken`
/// through every spawned activity, which is more machinery than
/// the single-tenant deploy needs. Operators wanting zero data
/// loss should drain via the systemd `ExecStop=` hook with a
/// short pre-stop sleep before SIGTERM, so in-flight reviews
/// reach their commit-status post.
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(error) = signal::ctrl_c().await {
            tracing::warn!(error = %error, "ctrl_c handler failed; shutdown trigger disabled");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        let mut term = match unix_signal(SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(error) => {
                tracing::warn!(error = %error, "SIGTERM handler init failed");
                return;
            }
        };
        term.recv().await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {
            tracing::info!("received SIGINT; draining listener");
        }
        () = terminate => {
            tracing::info!("received SIGTERM; draining listener");
        }
    }
}

/// Compute the per-store XDG default sqlite path for `filename`. Thin
/// wrapper around the pure [`compose_state_path`] so unit tests don't
/// have to mutate the process env.
fn default_state_path(filename: &str) -> PathBuf {
    let xdg = env::var_os("XDG_STATE_HOME").map(PathBuf::from);
    let home = env::var_os("HOME").map(PathBuf::from);
    compose_state_path(xdg.as_deref(), home.as_deref(), filename)
}

/// Create the parent directory of `path` if it doesn't exist. The
/// SQLite stores' `open()` would otherwise fail with a confusing
/// "unable to open database file" on first run when the XDG state
/// dir is missing. `create_dir_all` is idempotent.
fn ensure_parent_dir(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    Ok(())
}

/// Read an env var, treating both "unset" and "empty / whitespace-only"
/// as `None`. Most operator-facing env vars take a meaningful default
/// when unset; an explicit empty assignment (`FOO=`) is almost always
/// a misconfiguration that should fall through to the same default
/// rather than silently producing a broken empty string.
fn read_non_empty_env(name: &str) -> Option<String> {
    match env::var(name) {
        Ok(value) if value.trim().is_empty() => {
            tracing::warn!(
                env = name,
                "env var set to an empty/whitespace value; treating as unset"
            );
            None
        }
        Ok(value) => Some(value),
        Err(_) => None,
    }
}

/// Parse `LLM_OMIT_TEMPERATURE` (already read through
/// [`read_non_empty_env`], so `None` means unset or blank). Uses the
/// `AR_GATEWAY_BARE` vocabulary. Unlike [`parse_env`], an unrecognised
/// value fails startup: silently keeping `temperature` would make every
/// review fail against `OpenAI` reasoning models.
fn parse_llm_omit_temperature(raw: Option<&str>) -> Result<bool> {
    match raw.map(str::trim).map(str::to_ascii_lowercase) {
        None => Ok(false),
        Some(value) if matches!(value.as_str(), "1" | "true" | "yes" | "on") => Ok(true),
        Some(value) if matches!(value.as_str(), "0" | "false" | "no" | "off") => Ok(false),
        Some(_) => anyhow::bail!(
            "LLM_OMIT_TEMPERATURE has an unrecognized value; use true/false, yes/no, on/off, or 1/0"
        ),
    }
}

/// Trim an optional CI action token and reject invalid configured values.
fn validate_ci_review_token(raw: Option<String>) -> Result<Option<String>> {
    let Some(raw_token) = raw else {
        return Ok(None);
    };
    let token = raw_token.trim().to_owned();
    if token.is_empty() {
        return Ok(None);
    }
    if token.len() < 32 {
        anyhow::bail!(
            "AR_CI_REVIEW_TOKEN is too short; configure a strong token of at least 32 characters"
        );
    }
    Ok(Some(token))
}

/// Parse an env var as an integer, distinguishing "unset" from
/// "set but unparseable". The previous `.parse::<X>().ok()` pattern
/// silently swallowed garbage values like `AR_REVIEW_CONCURRENCY=ten`,
/// leaving the operator with no signal that their config didn't take
/// effect. This warn-and-fall-through variant surfaces the typo.
fn parse_env<T>(name: &str) -> Option<T>
where
    T: FromStr,
    <T as FromStr>::Err: fmt::Display,
{
    let raw = read_non_empty_env(name)?;
    match raw.parse::<T>() {
        Ok(value) => Some(value),
        Err(error) => {
            tracing::warn!(
                env = name,
                value = %raw,
                error = %error,
                "env var set to an unparseable value; using the built-in default"
            );
            None
        }
    }
}

/// Log the startup `git --version` probe's output, warning when the git is
/// too old for the local pull request diff (`--attr-source`, git 2.42).
/// Reviews still run, on the host's diff, so the gateway does not bail.
fn log_git_version(version_output: &str) {
    let version = version_output.trim();
    match ar_review::local_diff_git_version_warning(version) {
        None => tracing::info!(version, "git OK"),
        Some(warning) => tracing::warn!(version, "{warning}"),
    }
}

/// Configure the same optional Cheap provider for the gateway and backfill.
fn with_cheap_tier(
    mut router: LlmRouter,
    llm_base: &str,
    llm_api_key: Option<&str>,
    omit_temperature: bool,
) -> Result<LlmRouter> {
    if let Some(cheap_model) = read_non_empty_env("LLM_CHEAP_MODEL") {
        let cheap_base =
            read_non_empty_env("LLM_CHEAP_BASE_URL").unwrap_or_else(|| llm_base.to_owned());
        let cheap_key =
            read_non_empty_env("LLM_CHEAP_API_KEY").or_else(|| llm_api_key.map(str::to_owned));
        let provider = Arc::new(
            OpenAiProvider::new(&cheap_base, cheap_key.as_deref(), &cheap_model)
                .context("cheap LLM provider")?
                .with_omit_temperature(omit_temperature),
        );
        router = router.with(ModelTier::Cheap, provider);
        tracing::info!(model = %cheap_model, "cheap tier configured");
    } else {
        tracing::info!("LLM_CHEAP_MODEL not set; cheap tier disabled");
    }

    Ok(router)
}

/// Open the gateway's existing findings database and configure its Cheap tier.
///
/// # Errors
/// Returns an error for missing or ephemeral storage and invalid model settings.
#[inline]
pub async fn outcome_backfill() -> Result<(ar_index::SqliteFindingStore, LlmRouter)> {
    let history = read_non_empty_env("AR_HISTORY_DB").map_or_else(
        || default_state_path("history.db"),
        |path| PathBuf::from(path.trim()),
    );
    let configured = env::var_os("AR_FINDINGS_DB");
    let value = configured
        .as_ref()
        .map(|path| {
            path.to_str()
                .context("AR_FINDINGS_DB must contain valid Unicode")
        })
        .transpose()?;
    let path = ar_index::resolve_findings_path(&history, value)
        .context("backfill requires a persistent findings database")?;
    anyhow::ensure!(
        path.is_file(),
        "missing findings database at {}",
        path.display()
    );
    let llm = with_cheap_tier(
        LlmRouter::new(),
        &read_non_empty_env("LLM_BASE_URL").unwrap_or_default(),
        read_non_empty_env("LLM_API_KEY").as_deref(),
        parse_llm_omit_temperature(read_non_empty_env("LLM_OMIT_TEMPERATURE").as_deref())?,
    )?;
    Ok((ar_index::SqliteFindingStore::open(&path).await?, llm))
}

/// Drain signed close deliveries one at a time across both hosts.
async fn run_outcomes<F>(
    mut rx: mpsc::Receiver<(FindingPr, String, &'static str)>,
    observer: &dyn OutcomeObserver,
    mut evaluate: impl FnMut(FindingPr, String, &'static str) -> F,
) where
    F: Future<Output = ()>,
{
    while let Some((key, head, status)) = rx.recv().await {
        let pr = format!("{key:?}");
        if timeout(Duration::from_secs(300), evaluate(key, head, status))
            .await
            .is_err()
        {
            observer.evaluation(EvaluationResult::Failed);
            tracing::warn!(%pr, "PR outcome evaluation timed out after five minutes");
        }
    }
}

/// Build the bounded evaluator for close events and backfills.
#[inline]
#[must_use = "the judge must be invoked to evaluate a pull request"]
pub fn outcome_judge(llm: &LlmRouter) -> OutcomeJudge<'_> {
    // Reserving a judgment slot makes even an unknown verdict final for
    // this head. Leave findings retryable if there is no provider to call.
    let limit = if llm.provider(ModelTier::Cheap).is_ok() {
        parse_env::<usize>("AR_OUTCOME_MAX_JUDGED").unwrap_or(50)
    } else {
        0
    };
    OutcomeJudge::new(llm, limit)
}

#[cfg(test)]
mod tests {

    use super::*;

    use alloc::sync::Arc;
    use core::cell::{Cell, RefCell};
    use std::sync::Mutex;
    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};
    use tracing::subscriber::{set_default, with_default};
    use wiremock::matchers::{method, path};

    const TEST_GITHUB_KEY: &str = "-----BEGIN PRIVATE KEY-----\\nkey\\n-----END PRIVATE KEY-----";

    /// One captured tracing event: its level and every field rendered
    /// as a string (the message under `message`).
    #[derive(Debug, Clone)]
    #[expect(
        clippy::arbitrary_source_item_ordering,
        reason = "Show the level first when a captured event is printed in a test failure"
    )]
    struct CapturedEvent {
        level: tracing::Level,
        fields: Vec<(String, String)>,
    }

    impl CapturedEvent {
        fn field(&self, name: &str) -> Option<&str> {
            self.fields
                .iter()
                .find(|entry| entry.0 == name)
                .map(|entry| entry.1.as_str())
        }
    }

    /// Records every event's level and fields; the single capture
    /// helper for the startup logging tests.
    struct CapturingSubscriber {
        events: Arc<Mutex<Vec<CapturedEvent>>>,
    }

    impl tracing::Subscriber for CapturingSubscriber {
        fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn enter(&self, _span: &Id) {}

        #[expect(
            clippy::unwrap_used,
            reason = "The subscriber must append to the shared capture buffer"
        )]
        fn event(&self, event: &tracing::Event<'_>) {
            let mut visitor = FieldVisitor::default();
            event.record(&mut visitor);
            self.events.lock().unwrap().push(CapturedEvent {
                level: *event.metadata().level(),
                fields: visitor.fields,
            });
        }

        fn exit(&self, _span: &Id) {}
        fn new_span(&self, _span: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }

        fn record(&self, _span: &Id, _values: &Record<'_>) {}

        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}
    }

    #[derive(Default)]
    struct FieldVisitor {
        fields: Vec<(String, String)>,
    }

    impl Visit for FieldVisitor {
        fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
            self.fields.push((
                field.name().to_owned(),
                format!("{value:?}").trim_matches('"').to_owned(),
            ));
        }
        fn record_str(&mut self, field: &Field, value: &str) {
            self.fields
                .push((field.name().to_owned(), value.to_owned()));
        }

        fn record_u64(&mut self, field: &Field, value: u64) {
            self.fields
                .push((field.name().to_owned(), value.to_string()));
        }
    }

    /// A learnings store whose only job is to answer
    /// `list(Unscoped)` with a fixed count, or fail.
    struct UnscopedCountStore {
        unscoped: Option<u64>,
    }

    #[async_trait::async_trait]
    impl ar_index::LearningsStore for UnscopedCountStore {
        #[expect(
            clippy::unreachable,
            reason = "This test double is only used for the exercised store operations"
        )]
        async fn add(
            &self,
            _text: String,
            _source: ar_index::LearningSource,
            _embedding: Vec<f32>,
            _now: i64,
            _scope: &ar_index::RepoScope,
            _origin_pr: Option<u64>,
        ) -> Result<ar_index::LearningRecord, ar_index::LearningsError> {
            unreachable!("startup must not add learnings")
        }

        async fn list(
            &self,
            filter: ar_index::LearningsFilter,
        ) -> Result<Vec<ar_index::LearningRecord>, ar_index::LearningsError> {
            assert_eq!(filter, ar_index::LearningsFilter::Unscoped);
            let count = self
                .unscoped
                .ok_or_else(|| ar_index::LearningsError::Storage("disk on fire".into()))?;
            Ok((0..count)
                .map(|id| ar_index::LearningRecord {
                    id,
                    text: format!("legacy {id}"),
                    source: ar_index::LearningSource::Chat,
                    embedding: vec![0.0; 3],
                    created_at: 0,
                    repo: None,
                    origin_pr: None,
                })
                .collect())
        }

        #[expect(
            clippy::unreachable,
            reason = "This test double is only used for the exercised store operations"
        )]
        async fn query_nearest(
            &self,
            _query: &[f32],
            _top_k: usize,
            _scope: &ar_index::RepoScope,
        ) -> Result<Vec<ar_index::ScoredLearning>, ar_index::LearningsError> {
            unreachable!("startup must not query learnings")
        }
        #[expect(
            clippy::unreachable,
            reason = "This test double is only used for the exercised store operations"
        )]
        async fn remove(
            &self,
            _id: u64,
            _scope: Option<&ar_index::RepoScope>,
        ) -> Result<(), ar_index::LearningsError> {
            unreachable!("startup must not remove learnings")
        }
    }

    /// Events logged by [`log_git_version`] for `version_output`.
    #[expect(
        clippy::unwrap_used,
        reason = "The capture buffer must remain available after recording the Git version event"
    )]
    fn capture_git_version_log(version_output: &str) -> Vec<CapturedEvent> {
        let events = Arc::new(Mutex::new(Vec::new()));
        let subscriber = CapturingSubscriber {
            events: Arc::clone(&events),
        };
        with_default(subscriber, || log_git_version(version_output));
        let captured = events.lock().unwrap().clone();
        captured
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "A missing fixture entry fails this exact-shape check"
    )]
    fn startup_warns_when_git_is_too_old_for_the_local_diff() {
        let events = capture_git_version_log("git version 2.39.5\n");
        assert_eq!(events.len(), 1, "expected one event, got {events:?}");
        let event = &events[0];
        assert_eq!(event.level, tracing::Level::WARN, "{event:?}");
        let message = event.field("message").unwrap_or_default();
        assert!(message.contains("2.42"), "{message}");
        assert!(message.contains("host's diff"), "{message}");
        assert_eq!(event.field("version"), Some("git version 2.39.5"));
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "A missing fixture entry fails this exact-shape check"
    )]
    fn startup_logs_git_ok_when_git_supports_the_local_diff() {
        let events = capture_git_version_log("git version 2.47.1\n");
        assert_eq!(events.len(), 1, "expected one event, got {events:?}");
        assert_eq!(events[0].level, tracing::Level::INFO, "{events:?}");
        assert_eq!(events[0].field("message"), Some("git OK"));
    }

    /// Messages of the events captured so far, in order.
    #[expect(
        clippy::unwrap_used,
        reason = "The capture buffer must remain available when reading the recorded messages"
    )]
    fn captured_messages(events: &Mutex<Vec<CapturedEvent>>) -> Vec<String> {
        events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| event.field("message").map(str::to_owned))
            .collect()
    }

    #[tokio::test(start_paused = true)]
    #[expect(
        clippy::unwrap_used,
        reason = "the test queue has room for both requests"
    )]
    async fn stalled_outcome_does_not_block_the_next_provider() {
        let (tx, rx) = mpsc::channel(2);
        for provider in ["github", "forgejo"] {
            let key = FindingPr {
                provider: provider.to_owned(),
                owner: "o".into(),
                repo: "r".into(),
                pr_number: 1,
            };
            tx.try_send((key, "deadbeef".into(), "merged")).unwrap();
        }
        drop(tx);
        let completed = &RefCell::new(Vec::new());
        let metrics = Arc::new(Metrics::default());
        let observer = MetricsObserver::new(Arc::clone(&metrics));
        let worker = run_outcomes(rx, &observer, |key, _, _| async move {
            if key.provider == "github" {
                sleep(Duration::from_secs(600)).await;
            }
            completed.borrow_mut().push(key.provider);
        });
        timeout(Duration::from_secs(301), worker).await.unwrap();
        assert_eq!(completed.borrow().as_slice(), ["forgejo"]);
        assert!(metrics
            .render()
            .contains("auto_review_outcome_evaluations_total{result=\"failed\"} 1\n"));
    }

    #[tokio::test]
    #[expect(
        clippy::expect_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    async fn gateway_github_host_is_seeded_with_the_startup_bot_login() {
        let app_id: i32 = 1;
        let github = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/app"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "id": app_id, "slug": "looked-up" })),
            )
            .expect(0)
            .mount(&github)
            .await;
        let client = ar_github::Client::new(&github.uri(), "app-jwt").expect("client");
        let host = github_review_host(client, "configured[bot]");

        let login = ar_forge::ReviewHost::bot_login(host.as_ref())
            .await
            .expect("seeded login");

        assert_eq!(login, "configured[bot]");
    }

    #[tokio::test]
    #[expect(
        clippy::expect_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    async fn ar_bot_login_wins_over_user_lookup_on_the_gateway_forgejo_host() {
        let user_id: i32 = 7;
        let forgejo = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/api/v1/user"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "id": user_id, "login": "token-owner" })),
            )
            .expect(0)
            .mount(&forgejo)
            .await;
        let config = ForgejoStartupConfig {
            webhook_secret: "secret".to_owned(),
            base_url: forgejo.uri(),
            token: "tok".to_owned(),
        };

        let (identity, host) = startup_bot_identity_and_forgejo_host(
            BotIdentityEnvValues {
                login: Some("custom-bot"),
                name: None,
            },
            Some(&config),
        )
        .expect("startup");
        let forgejo_host = host.expect("forgejo host");

        let login = ar_forge::ReviewHost::bot_login(forgejo_host.as_ref())
            .await
            .expect("seeded login");

        assert_eq!(
            (identity.login.as_str(), login.as_str()),
            ("custom-bot", "custom-bot")
        );
    }

    #[expect(
        clippy::unwrap_used,
        reason = "The capture buffer must remain available after recording the learnings count"
    )]
    async fn capture_unscoped_learnings_log(unscoped: Option<u64>) -> Vec<CapturedEvent> {
        let events = Arc::new(Mutex::new(Vec::new()));
        let subscriber = CapturingSubscriber {
            events: Arc::clone(&events),
        };
        let _guard = set_default(subscriber);
        warn_on_unscoped_learnings(&UnscopedCountStore { unscoped }).await;
        let captured = events.lock().unwrap().clone();
        captured
    }

    #[tokio::test]
    #[expect(
        clippy::indexing_slicing,
        reason = "A missing fixture entry fails this exact-shape check"
    )]
    async fn startup_warns_once_with_the_count_of_unscoped_learnings() {
        let events = capture_unscoped_learnings_log(Some(3)).await;
        assert_eq!(events.len(), 1, "expected one event, got {events:?}");
        let event = &events[0];
        assert_eq!(event.level, tracing::Level::WARN);
        assert_eq!(event.field("unscoped_learnings"), Some("3"));
        let message = event.field("message").unwrap_or_default();
        assert!(
            message.contains("excluded from retrieval"),
            "message should say the learnings are excluded, got: {message}"
        );
    }

    #[tokio::test]
    async fn startup_logs_nothing_when_no_learnings_are_unscoped() {
        let events = capture_unscoped_learnings_log(Some(0)).await;
        assert!(events.is_empty(), "expected no events, got {events:?}");
    }

    #[tokio::test]
    #[expect(
        clippy::indexing_slicing,
        reason = "A missing fixture entry fails this exact-shape check"
    )]
    async fn startup_logs_and_continues_when_counting_unscoped_learnings_fails() {
        let events = capture_unscoped_learnings_log(None).await;
        assert_eq!(events.len(), 1, "expected one event, got {events:?}");
        assert!(
            events[0]
                .field("error")
                .is_some_and(|error| error.contains("disk on fire")),
            "the failure should carry the store error, got {events:?}"
        );
        assert!(events[0].field("unscoped_learnings").is_none());
    }

    #[test]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn hyphenated_bot_identity_is_the_startup_default_for_poller_and_info() {
        let identity = resolve_bot_identity(BotIdentityEnvValues {
            login: None,
            name: None,
        })
        .unwrap();

        assert_eq!(identity.login, "auto-review");
        assert_eq!(
            identity.name, identity.login,
            "AR_BOT_NAME should inherit the effective AR_BOT_LOGIN default when unset"
        );
    }

    #[test]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn explicit_hyphenated_bot_login_is_preserved_and_name_inherits_it() {
        let identity = resolve_bot_identity(BotIdentityEnvValues {
            login: Some("auto-review"),
            name: None,
        })
        .unwrap();

        assert_eq!(identity.login, "auto-review");
        assert_eq!(identity.name, "auto-review");
    }

    #[test]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn explicit_bot_name_can_override_login_for_mentions() {
        let identity = resolve_bot_identity(BotIdentityEnvValues {
            login: Some("forgejo-bot"),
            name: Some("auto-review"),
        })
        .unwrap();

        assert_eq!(identity.login, "forgejo-bot");
        assert_eq!(identity.name, "auto-review");
    }

    #[test]
    fn ci_review_token_unset_empty_or_whitespace_disables_endpoint() {
        for raw in [None, Some(""), Some("   \t\n  ")] {
            let validated = validate_ci_review_token(raw.map(str::to_owned));

            assert!(
                matches!(validated, Ok(None)),
                "expected {raw:?} to disable the CI review endpoint, got {validated:?}"
            );
        }
    }

    #[test]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn ci_review_token_accepts_strong_random_value() {
        let token = "0".repeat(32);

        let validated = validate_ci_review_token(Some(token.clone()));

        assert_eq!(validated.unwrap(), Some(token));
    }

    #[test]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn ci_review_token_rejects_short_non_empty_value() {
        let rejected_token = "abc123-value";
        let err = validate_ci_review_token(Some(rejected_token.to_owned())).unwrap_err();
        let message = err.to_string();

        assert!(
            message.contains("AR_CI_REVIEW_TOKEN"),
            "error should name AR_CI_REVIEW_TOKEN, got: {message}"
        );
        assert!(
            message.contains("too short") || message.contains("strong token"),
            "error should explain the token is too short or needs a strong token, got: {message}"
        );
        assert!(
            !message.contains(rejected_token),
            "error must not echo the rejected token value, got: {message}"
        );
    }

    fn github_only_values() -> GatewayStartupEnvValues<'static> {
        GatewayStartupEnvValues {
            bind: None,
            webhook_secret: None,
            forgejo_base_url: None,
            ar_forgejo_token: None,
            llm_base_url: Some("https://llm.example.test/v1"),
            llm_reasoning_model: None,
            github: GitHubStartupEnvValues {
                app_id: Some("12345"),
                private_key: Some(TEST_GITHUB_KEY),
                webhook_secret: Some("github-webhook-secret-value"),
                api_url: None,
            },
        }
    }

    #[test]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn github_bot_identity_defaults_to_app_slug_and_honors_overrides() {
        let app = ar_github::AppInfo {
            id: 1,
            slug: "acme-review".to_owned(),
            name: "Acme Review".to_owned(),
        };

        let defaults = resolve_github_bot_identity(None, None, Some(&app)).unwrap();
        let overridden =
            resolve_github_bot_identity(Some("reviewer[bot]"), Some("@reviewer"), None).unwrap();
        let login_only = resolve_github_bot_identity(Some("reviewer[bot]"), None, None).unwrap();

        assert_eq!(defaults.login, "acme-review[bot]");
        assert_eq!(defaults.name, "acme-review");
        assert_eq!(overridden.login, "reviewer[bot]");
        assert_eq!(overridden.name, "reviewer");
        assert_eq!(login_only.name, "reviewer");
    }

    #[test]
    #[expect(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn startup_config_accepts_github_app_without_forgejo() {
        let config = GatewayStartupConfig::from_env_values(github_only_values()).unwrap();

        assert!(config.forgejo.is_none());
        let github = config.github.expect("github config");
        assert_eq!(github.app_id, 12345);
        assert_eq!(github.api_url, "https://api.github.com");
        assert_eq!(github.webhook_secret, "github-webhook-secret-value");
        // Escaped newlines from single-line env files become real newlines.
        assert_eq!(
            github.private_key,
            "-----BEGIN PRIVATE KEY-----\nkey\n-----END PRIVATE KEY-----"
        );
    }

    #[test]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn startup_config_rejects_partial_github_app_config_without_leaking_values() {
        for (missing_name, values) in [
            (
                "GITHUB_APP_ID",
                GatewayStartupEnvValues {
                    github: GitHubStartupEnvValues {
                        app_id: None,
                        ..github_only_values().github
                    },
                    ..github_only_values()
                },
            ),
            (
                "GITHUB_APP_PRIVATE_KEY",
                GatewayStartupEnvValues {
                    github: GitHubStartupEnvValues {
                        private_key: None,
                        ..github_only_values().github
                    },
                    ..github_only_values()
                },
            ),
            (
                "GITHUB_WEBHOOK_SECRET",
                GatewayStartupEnvValues {
                    github: GitHubStartupEnvValues {
                        webhook_secret: None,
                        ..github_only_values().github
                    },
                    ..github_only_values()
                },
            ),
            (
                "GITHUB_APP_ID",
                GatewayStartupEnvValues {
                    github: GitHubStartupEnvValues {
                        app_id: Some("not-a-number"),
                        ..github_only_values().github
                    },
                    ..github_only_values()
                },
            ),
        ] {
            let message = GatewayStartupConfig::from_env_values(values)
                .unwrap_err()
                .to_string();
            assert!(
                message.contains(missing_name),
                "error should name {missing_name}, got: {message}"
            );
            assert!(
                !message.contains("github-webhook-secret-value")
                    && !message.contains("BEGIN PRIVATE KEY"),
                "error must not leak configured values, got: {message}"
            );
        }
    }

    #[test]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn startup_config_without_any_provider_still_requires_forgejo() {
        let message = GatewayStartupConfig::from_env_values(GatewayStartupEnvValues {
            github: GitHubStartupEnvValues::default(),
            ..github_only_values()
        })
        .unwrap_err()
        .to_string();

        assert!(
            message.contains("WEBHOOK_SECRET") || message.contains("FORGEJO_BASE_URL"),
            "with no provider configured the Forgejo requirements apply, got: {message}"
        );
    }

    #[test]
    #[expect(
        clippy::panic,
        reason = "An unexpected startup outcome should fail the test with its diagnostic"
    )]
    fn inner_gateway_oci_env_accepts_github_only_provider_config() {
        let source = HashMap::from([
            ("LLM_BASE_URL", "https://llm.example.test/v1"),
            ("GITHUB_APP_ID", "12345"),
            ("GITHUB_APP_PRIVATE_KEY", "github-private-key-value"),
            ("GITHUB_WEBHOOK_SECRET", "github-webhook-secret-value"),
            ("GITHUB_API_URL", "https://ghe.example.test/api/v3"),
        ]);

        let process_env = inner_gateway_process_env_from_lookup(|name| {
            Ok(source.get(name).map(|value| (*value).to_owned()))
        })
        .unwrap_or_else(|diagnostic| {
            panic!("GitHub-only env should stage inner gateway env: {diagnostic:?}")
        });
        let env = process_env_map(&process_env);

        for name in [
            "GITHUB_APP_ID",
            "GITHUB_APP_PRIVATE_KEY",
            "GITHUB_WEBHOOK_SECRET",
            "GITHUB_API_URL",
        ] {
            assert!(
                env.contains_key(name),
                "inner gateway env must include {name}"
            );
        }
        assert!(!env.contains_key("FORGEJO_BASE_URL"));
    }

    #[test]
    #[expect(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn startup_config_from_explicit_env_values_applies_defaults_and_safe_validation() {
        let webhook_value = "webhook-value-for-test";
        let forgejo_value = "forgejo-value-for-test";
        let values = GatewayStartupEnvValues {
            bind: None,
            webhook_secret: Some(webhook_value),
            forgejo_base_url: Some("https://forgejo.example.test"),
            ar_forgejo_token: Some(forgejo_value),
            llm_base_url: Some("https://llm.example.test/v1"),
            llm_reasoning_model: None,
            github: GitHubStartupEnvValues::default(),
        };

        let config = GatewayStartupConfig::from_env_values(values).unwrap();

        assert_eq!(config.bind, "0.0.0.0:8080");
        let forgejo = config.forgejo.as_ref().expect("forgejo config");
        assert_eq!(forgejo.webhook_secret, webhook_value);
        assert_eq!(forgejo.base_url, "https://forgejo.example.test");
        assert_eq!(forgejo.token, forgejo_value);
        assert!(config.github.is_none());
        assert_eq!(config.llm_base_url, "https://llm.example.test/v1");
        assert_eq!(config.llm_reasoning_model, "qwen2.5-coder:32b");

        for (missing_name, missing_values) in [
            (
                "WEBHOOK_SECRET",
                GatewayStartupEnvValues {
                    webhook_secret: None,
                    ..values
                },
            ),
            (
                "FORGEJO_BASE_URL",
                GatewayStartupEnvValues {
                    forgejo_base_url: None,
                    ..values
                },
            ),
            (
                "AR_FORGEJO_TOKEN",
                GatewayStartupEnvValues {
                    ar_forgejo_token: None,
                    ..values
                },
            ),
            (
                "LLM_BASE_URL",
                GatewayStartupEnvValues {
                    llm_base_url: None,
                    ..values
                },
            ),
        ] {
            let err = GatewayStartupConfig::from_env_values(missing_values).unwrap_err();
            let message = err.to_string();

            assert!(
                message.contains(missing_name),
                "missing {missing_name} error should name the env var, got: {message}"
            );
            assert!(
                !message.contains(webhook_value) && !message.contains(forgejo_value),
                "missing {missing_name} error must not leak configured values, got: {message}"
            );
        }

        let whitespace_model_err = GatewayStartupConfig::from_env_values(GatewayStartupEnvValues {
            llm_reasoning_model: Some(" \t\n "),
            ..values
        })
        .unwrap_err();
        let message = whitespace_model_err.to_string();

        assert!(
            message.contains("LLM_REASONING_MODEL"),
            "whitespace reasoning model error should name LLM_REASONING_MODEL, got: {message}"
        );
        assert!(
            message.contains("empty") || message.contains("whitespace"),
            "whitespace reasoning model error should explain the value is empty/whitespace, got: {message}"
        );
        assert!(
            !message.contains(webhook_value) && !message.contains(forgejo_value),
            "whitespace reasoning model error must not leak configured values, got: {message}"
        );
    }

    #[test]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn launcher_decision_defaults_to_oci_and_fails_closed_when_setup_unavailable() {
        let err = select_gateway_launcher(
            GatewayLauncherEnvValues {
                bare: None,
                external_isolation: None,
            },
            || {
                Err(OciSetupDiagnostic::new(
                    "rootless OCI setup failed while preparing /run/secrets/ar-token",
                ))
            },
        )
        .unwrap_err();
        let message = err.to_string();

        assert!(
            message.contains("OCI"),
            "default gateway launcher failure should identify the OCI launcher path, got: {message}"
        );
        assert!(
            message.contains("setup failed") || message.contains("inner gateway startup"),
            "default gateway launcher failure should report sanitized OCI setup failure context, got: {message}"
        );
        assert!(
            message.contains("AR_GATEWAY_BARE") || message.contains("--bare"),
            "default gateway launcher failure should name the explicit bare opt-out, got: {message}"
        );
        assert!(
            !message.contains("ar-token") && !message.contains("/run/secrets"),
            "launcher diagnostics must not echo secret-bearing paths, got: {message}"
        );
    }

    #[test]
    #[expect(
        clippy::panic,
        reason = "An unexpected startup outcome should fail the test with its diagnostic"
    )]
    fn embedded_oci_gateway_with_packaged_inputs_returns_finished_after_fake_launcher_success() {
        let launched = Cell::new(false);
        let packaged_inputs = EmbeddedOciGatewayInputs {
            bundle_path: Path::new("/nix/store/test-ar-gateway-embedded-oci-rootfs"),
            runtime_path: Path::new("/nix/store/test-embedded-youki-runtime"),
        };

        let outcome = prepare_embedded_oci_gateway_with_inputs(packaged_inputs, |inputs| {
            launched.set(true);
            assert_eq!(inputs.bundle_path, packaged_inputs.bundle_path);
            assert_eq!(inputs.runtime_path, packaged_inputs.runtime_path);
            Ok(GatewayLaunchOutcome::OuterLauncherFinished)
        })
        .unwrap_or_else(|diagnostic| {
            panic!(
                "valid packaged OCI inputs plus fake launcher success should return OuterLauncherFinished, got setup diagnostic: {diagnostic:?}"
            )
        });

        assert!(launched.get(), "fake OCI launcher should be invoked");
        assert_eq!(outcome, GatewayLaunchOutcome::OuterLauncherFinished);
    }

    #[test]
    #[expect(
        clippy::panic,
        reason = "An unexpected startup outcome should fail the test with its diagnostic"
    )]
    fn embedded_oci_gateway_accepts_portable_release_root_relocated_bundle_and_launcher() {
        let launched = Cell::new(false);
        let portable_inputs = EmbeddedOciGatewayInputs {
            bundle_path: Path::new("/tmp/extracted/nix/store/test-ar-gateway-embedded-oci-rootfs"),
            runtime_path: Path::new("/tmp/extracted/bin/youki"),
        };

        let outcome = prepare_embedded_oci_gateway_with_inputs(portable_inputs, |inputs| {
            launched.set(true);
            assert_eq!(inputs.bundle_path, portable_inputs.bundle_path);
            assert_eq!(inputs.runtime_path, portable_inputs.runtime_path);
            Ok(GatewayLaunchOutcome::OuterLauncherFinished)
        })
        .unwrap_or_else(|diagnostic| {
            panic!(
                "portable release-root relocated OCI inputs plus fake launcher success should return OuterLauncherFinished, got setup diagnostic: {diagnostic:?}"
            )
        });

        assert!(
            launched.get(),
            "portable release-root youki launcher should be invoked"
        );
        assert_eq!(outcome, GatewayLaunchOutcome::OuterLauncherFinished);
    }

    #[test]
    #[expect(
        clippy::panic,
        reason = "An unexpected startup outcome should fail the test with its diagnostic"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn embedded_oci_gateway_consumes_wrapper_packaged_paths_from_explicit_env_values() {
        let bundle_path = Path::new("/nix/store/wrapper-provided-ar-gateway-embedded-oci-rootfs");
        let runtime_path = Path::new("/nix/store/wrapper-provided-embedded-youki-runtime");
        let env_values = EmbeddedOciGatewayEnvValues {
            bundle_path: Some(bundle_path.to_str().unwrap()),
            runtime_path: Some(runtime_path.to_str().unwrap()),
        };
        let launched = Cell::new(false);

        let outcome = prepare_embedded_oci_gateway_from_env_values(env_values, |inputs| {
            launched.set(true);
            assert_eq!(
                inputs.bundle_path, bundle_path,
                "OCI preparation must use AR_GATEWAY_EMBEDDED_OCI_BUNDLE_PATH from the wrapper"
            );
            assert_eq!(
                inputs.runtime_path, runtime_path,
                "OCI preparation must use AR_GATEWAY_EMBEDDED_OCI_RUNTIME_PATH from the wrapper"
            );
            Ok(GatewayLaunchOutcome::OuterLauncherFinished)
        })
        .unwrap_or_else(|diagnostic| {
            panic!(
                "wrapper-provided packaged OCI env values plus fake launcher success should return OuterLauncherFinished, got setup diagnostic: {diagnostic:?}"
            )
        });

        assert!(launched.get(), "fake OCI launcher should be invoked");
        assert_eq!(outcome, GatewayLaunchOutcome::OuterLauncherFinished);
    }

    #[test]
    #[expect(
        clippy::panic,
        reason = "An unexpected startup outcome should fail the test with its diagnostic"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn embedded_oci_gateway_rejects_relative_packaged_paths_before_runtime_lookup() {
        for (case, packaged_inputs) in [
            (
                "relative runtime",
                EmbeddedOciGatewayInputs {
                    bundle_path: Path::new("/nix/store/test-ar-gateway-embedded-oci-rootfs"),
                    runtime_path: Path::new(
                        "secret-bearing-relative-runtime-/run/secrets/ar-token",
                    ),
                },
            ),
            (
                "relative bundle",
                EmbeddedOciGatewayInputs {
                    bundle_path: Path::new("secret-bearing-relative-bundle-/run/secrets/ar-token"),
                    runtime_path: Path::new("/nix/store/test-embedded-youki-runtime"),
                },
            ),
        ] {
            let diagnostic = prepare_embedded_oci_gateway_with_inputs(packaged_inputs, |_inputs| {
                panic!("{case} must be rejected before PATH/runtime lookup")
            })
            .unwrap_err();
            let message = format!("{diagnostic:?}");

            assert!(
                message.contains("absolute") || message.contains("package"),
                "{case} diagnostic should explain packaged OCI paths must be absolute/package-resolved, got: {message}"
            );
            assert!(
                !message.contains("secret-bearing")
                    && !message.contains("ar-token")
                    && !message.contains("/run/secrets"),
                "{case} diagnostic must not leak raw secret-bearing paths, got: {message}"
            );
        }
    }

    #[test]
    #[expect(
        clippy::panic,
        reason = "An unexpected startup outcome should fail the test with its diagnostic"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn embedded_oci_gateway_rejects_unpackaged_absolute_paths_before_runtime_lookup() {
        for (case, packaged_inputs) in [
            (
                "tmp runtime",
                EmbeddedOciGatewayInputs {
                    bundle_path: Path::new("/nix/store/test-ar-gateway-embedded-oci-rootfs"),
                    runtime_path: Path::new("/tmp/secret-bearing-youki-/run/secrets/ar-token"),
                },
            ),
            (
                "home bundle",
                EmbeddedOciGatewayInputs {
                    bundle_path: Path::new(
                        "/home/alice/secret-bearing-rootfs-/run/secrets/ar-token",
                    ),
                    runtime_path: Path::new("/nix/store/test-embedded-youki-runtime"),
                },
            ),
        ] {
            let diagnostic = prepare_embedded_oci_gateway_with_inputs(packaged_inputs, |_inputs| {
                panic!("{case} must be rejected before PATH/runtime lookup")
            })
            .unwrap_err();
            let message = format!("{diagnostic:?}");

            assert!(
                message.contains("/nix/store") || message.contains("package-resolved"),
                "{case} diagnostic should explain default packaged OCI paths must resolve through the Nix store, got: {message}"
            );
            assert!(
                !message.contains("secret-bearing")
                    && !message.contains("ar-token")
                    && !message.contains("/run/secrets")
                    && !message.contains("/tmp/")
                    && !message.contains("/home/alice"),
                "{case} diagnostic must redact rejected absolute paths, got: {message}"
            );
        }
    }

    #[test]
    #[expect(
        clippy::panic,
        reason = "An unexpected startup outcome should fail the test with its diagnostic"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn embedded_oci_gateway_rejects_nix_store_paths_with_traversal_components() {
        for (case, packaged_inputs) in [
            (
                "traversing runtime",
                EmbeddedOciGatewayInputs {
                    bundle_path: Path::new("/nix/store/test-ar-gateway-embedded-oci-rootfs"),
                    runtime_path: Path::new("/nix/store/../../tmp/secret-bearing-youki"),
                },
            ),
            (
                "traversing bundle",
                EmbeddedOciGatewayInputs {
                    bundle_path: Path::new("/nix/store/../secret-bearing-rootfs"),
                    runtime_path: Path::new("/nix/store/test-embedded-youki-runtime"),
                },
            ),
        ] {
            let diagnostic = prepare_embedded_oci_gateway_with_inputs(packaged_inputs, |_inputs| {
                panic!("{case} must be rejected before runtime lookup")
            })
            .unwrap_err();
            let message = format!("{diagnostic:?}");

            assert!(
                message.contains("traversal"),
                "{case} diagnostic should reject traversal components, got: {message}"
            );
            assert!(
                !message.contains("secret-bearing") && !message.contains("/tmp/"),
                "{case} diagnostic must redact rejected traversal path details, got: {message}"
            );
        }
    }

    #[test]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn runtime_isolation_posture_classifies_oci_default_as_container_equivalent() {
        let posture = classify_runtime_isolation_posture(RuntimeIsolationPostureInput {
            bare: None,
            external_isolation: None,
            oci_setup_diagnostic: None,
            target_os: "linux",
        })
        .unwrap();

        assert_eq!(posture.kind, RuntimeIsolationPostureKind::OciDefault);
        assert!(
            posture.operator_label.contains("container") || posture.operator_label.contains("OCI")
        );
        assert!(posture
            .operator_detail
            .contains("container-equivalent isolation"));
    }

    #[test]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn runtime_isolation_posture_classifies_external_container_marker() {
        let posture = classify_runtime_isolation_posture(RuntimeIsolationPostureInput {
            bare: None,
            external_isolation: Some("container"),
            oci_setup_diagnostic: None,
            target_os: "linux",
        })
        .unwrap();

        assert_eq!(posture.kind, RuntimeIsolationPostureKind::ExternalContainer);
        assert!(posture.operator_label.contains("external container"));
        assert!(posture.operator_detail.contains("already inside"));
    }

    #[test]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn runtime_isolation_posture_classifies_explicit_bare_without_isolation_claim() {
        let posture = classify_runtime_isolation_posture(RuntimeIsolationPostureInput {
            bare: Some("true"),
            external_isolation: None,
            oci_setup_diagnostic: None,
            target_os: "linux",
        })
        .unwrap();

        assert_eq!(posture.kind, RuntimeIsolationPostureKind::ExplicitBare);
        assert!(posture.operator_label.contains("bare"));
        assert!(posture
            .operator_detail
            .contains("only application-level controls"));
        assert!(!posture
            .operator_detail
            .contains("container-equivalent isolation is active"));
    }

    #[test]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn runtime_isolation_posture_redacts_secret_bearing_oci_setup_failure() {
        let posture = classify_runtime_isolation_posture(RuntimeIsolationPostureInput {
            bare: None,
            external_isolation: None,
            oci_setup_diagnostic: Some(OciSetupDiagnostic::new(
                "youki failed while opening /run/secrets/ar-token from secret-bearing bundle",
            )),
            target_os: "linux",
        })
        .unwrap();

        assert_eq!(posture.kind, RuntimeIsolationPostureKind::OciSetupFailure);
        assert!(posture.operator_detail.contains("OCI setup failed"));
        assert!(posture.operator_detail.contains("AR_GATEWAY_BARE"));
        assert!(
            !posture.operator_detail.contains("/run/secrets")
                && !posture.operator_detail.contains("ar-token")
                && !posture.operator_detail.contains("secret-bearing"),
            "operator-visible posture details must redact secret-bearing diagnostics: {}",
            posture.operator_detail
        );
    }

    #[test]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn runtime_isolation_posture_classifies_unsupported_platform_when_target_seam_reports_it() {
        let posture = classify_runtime_isolation_posture(RuntimeIsolationPostureInput {
            bare: None,
            external_isolation: None,
            oci_setup_diagnostic: None,
            target_os: "windows",
        })
        .unwrap();

        assert_eq!(
            posture.kind,
            RuntimeIsolationPostureKind::UnsupportedPlatform
        );
        assert!(posture.operator_label.contains("unsupported platform"));
        assert!(
            posture.operator_detail.contains("bare") || posture.operator_detail.contains("OCI")
        );
    }

    fn required_inner_gateway_env_source() -> HashMap<&'static str, &'static str> {
        HashMap::from([
            ("WEBHOOK_SECRET", "webhook-secret-value-that-must-not-leak"),
            ("FORGEJO_BASE_URL", "https://forgejo.example.test"),
            ("AR_FORGEJO_TOKEN", "forgejo-token-value-that-must-not-leak"),
            ("LLM_BASE_URL", "https://llm.example.test/v1"),
            ("AR_GATEWAY_BIND", "127.0.0.1:9090"),
            ("LLM_REASONING_MODEL", "qwen-test-model"),
        ])
    }

    fn process_env_map(entries: &[(String, String)]) -> HashMap<&str, &str> {
        entries
            .iter()
            .map(|entry| (entry.0.as_str(), entry.1.as_str()))
            .collect::<HashMap<_, _>>()
    }

    fn assert_runtime_env_is_limited_to_rootless_session_allowlist(env: &[(String, String)]) {
        for entry in env {
            assert!(
                OCI_RUNTIME_ENV_ALLOWLIST.contains(&entry.0.as_str()),
                "OCI runtime env may only contain rootless session allowlist entries, got: {env:?}"
            );
        }
    }

    #[test]
    #[expect(
        clippy::panic,
        reason = "An unexpected startup outcome should fail the test with its diagnostic"
    )]
    fn inner_gateway_oci_env_allowlist_includes_required_config_and_excludes_unrelated_secret_names(
    ) {
        let mut source = required_inner_gateway_env_source();
        source.insert("LLM_API_KEY", "llm-api-key-value-that-must-not-leak");
        source.insert(
            "AWS_SECRET_ACCESS_KEY",
            "ambient-aws-secret-must-not-propagate",
        );
        source.insert("UNRELATED_TOKEN", "ambient-token-must-not-propagate");
        source.insert(
            "AR_GATEWAY_EMBEDDED_OCI_RUNTIME_PATH",
            "/tmp/unpackaged-youki",
        );
        source.insert("AR_GATEWAY_BARE", "true");
        source.insert("LLM_OMIT_TEMPERATURE", "true");
        source.insert("AR_OUTCOME_EVALUATION", "0");
        source.insert("AR_OUTCOME_MAX_JUDGED", "3");

        let process_env = inner_gateway_process_env_from_lookup(|name| {
            Ok(source.get(name).map(|value| (*value).to_owned()))
        })
        .unwrap_or_else(|diagnostic| {
            panic!("complete required env source should stage inner gateway env: {diagnostic:?}")
        });
        let env = process_env_map(&process_env);
        assert!(env.contains_key("AR_OUTCOME_EVALUATION"));
        assert!(env.contains_key("AR_OUTCOME_MAX_JUDGED"));

        for required_name in [
            "WEBHOOK_SECRET",
            "FORGEJO_BASE_URL",
            "AR_FORGEJO_TOKEN",
            "LLM_BASE_URL",
        ] {
            assert!(
                env.contains_key(required_name),
                "inner gateway env must include required config/secret {required_name}: {env:?}"
            );
        }

        assert_eq!(env.get("AR_GATEWAY_BIND"), Some(&"127.0.0.1:9090"));
        assert_eq!(env.get("LLM_REASONING_MODEL"), Some(&"qwen-test-model"));
        assert_eq!(
            env.get("LLM_OMIT_TEMPERATURE"),
            Some(&"true"),
            "the inner gateway builds the providers, so it must see LLM_OMIT_TEMPERATURE"
        );
        assert_eq!(
            env.get("LLM_API_KEY"),
            Some(&"llm-api-key-value-that-must-not-leak")
        );
        assert_eq!(
            env.get("AR_GATEWAY_EXTERNAL_ISOLATION"),
            Some(&"container"),
            "inner gateway must see the container marker from staged config.json, not runtime env inheritance"
        );

        for forbidden_name in [
            "AWS_SECRET_ACCESS_KEY",
            "UNRELATED_TOKEN",
            "AR_GATEWAY_EMBEDDED_OCI_RUNTIME_PATH",
            "AR_GATEWAY_BARE",
        ] {
            assert!(
                !env.contains_key(forbidden_name),
                "unrelated or outer-launcher-only env {forbidden_name} must not enter staged config: {env:?}"
            );
        }
        let rendered = format!("{process_env:?}");
        assert!(
            !rendered.contains("ambient-aws-secret-must-not-propagate")
                && !rendered.contains("ambient-token-must-not-propagate")
                && !rendered.contains("/tmp/unpackaged-youki"),
            "staged allowlist must not contain unrelated ambient values: {rendered}"
        );
    }

    #[test]
    #[expect(
        clippy::expect_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn llm_omit_temperature_accepts_bare_vocabulary_and_rejects_garbage() {
        assert!(parse_llm_omit_temperature(Some(" YES ")).expect("truthy value parses"));
        assert!(!parse_llm_omit_temperature(Some("off")).expect("falsy value parses"));
        assert!(!parse_llm_omit_temperature(None).expect("unset means false"));
        let message = parse_llm_omit_temperature(Some("maybe"))
            .expect_err("garbage must fail startup")
            .to_string();
        assert!(
            message.contains("LLM_OMIT_TEMPERATURE") && message.contains("on/off"),
            "error must name the variable and the accepted values: {message}"
        );
    }

    #[test]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn inner_gateway_oci_env_missing_required_diagnostic_omits_values() {
        let mut source = required_inner_gateway_env_source();
        source.remove("LLM_BASE_URL");
        source.insert("AWS_SECRET_ACCESS_KEY", "ambient-aws-secret-must-not-leak");

        let diagnostic = inner_gateway_process_env_from_lookup(|name| {
            Ok(source.get(name).map(|value| (*value).to_owned()))
        })
        .unwrap_err();
        let message = format!("{diagnostic:?}");

        assert!(
            message.contains("LLM_BASE_URL"),
            "missing required env diagnostic should name the missing key, got: {message}"
        );
        assert!(
            !message.contains("webhook-secret-value")
                && !message.contains("forgejo-token-value")
                && !message.contains("ambient-aws-secret")
                && !message.contains("https://forgejo.example.test"),
            "missing required env diagnostic must not leak configured values, got: {message}"
        );
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "A missing fixture entry fails this exact-shape check"
    )]
    #[expect(
        clippy::panic,
        reason = "An unexpected startup outcome should fail the test with its diagnostic"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn staged_oci_config_replaces_process_env_with_explicit_allowlist() {
        let mut source = required_inner_gateway_env_source();
        source.insert("LLM_API_KEY", "llm-api-key-value-that-must-not-leak");
        source.insert(
            "AWS_SECRET_ACCESS_KEY",
            "ambient-aws-secret-must-not-propagate",
        );
        let process_env = inner_gateway_process_env_from_lookup(|name| {
            Ok(source.get(name).map(|value| (*value).to_owned()))
        })
        .unwrap();

        let staged = staged_oci_config_with_process_env(
            serde_json::json!({
                "ociVersion": "1.0.2",
                "process": {
                    "args": ["/bin/auto-review", "gateway"],
                    "env": [
                        "PATH=/host/bin",
                        "AWS_SECRET_ACCESS_KEY=ambient-aws-secret-must-not-propagate",
                        "UNRELATED_TOKEN=ambient-token-must-not-propagate"
                    ]
                },
                "root": { "path": "rootfs", "readonly": true }
            }),
            &process_env,
        )
        .unwrap_or_else(|diagnostic| panic!("staged config should be produced: {diagnostic:?}"));

        let env_entries = staged["process"]["env"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry.as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        let rendered = format!("{env_entries:?}");

        assert!(
            rendered.contains("WEBHOOK_SECRET=webhook-secret-value-that-must-not-leak"),
            "staged OCI config must carry required gateway secrets in process.env"
        );
        assert!(
            rendered.contains("AR_GATEWAY_EXTERNAL_ISOLATION=container"),
            "staged OCI config must carry the inner isolation marker"
        );
        assert!(
            !rendered.contains("AWS_SECRET_ACCESS_KEY")
                && !rendered.contains("UNRELATED_TOKEN")
                && !rendered.contains("ambient-aws-secret-must-not-propagate")
                && !rendered.contains("ambient-token-must-not-propagate"),
            "staged OCI config must replace ambient config env with explicit allowlist: {rendered}"
        );
        assert_eq!(staged["root"]["path"], "rootfs");
    }

    #[test]
    #[expect(
        clippy::create_dir,
        reason = "The fixture parent already exists; an existing child directory should fail setup"
    )]
    #[expect(
        clippy::indexing_slicing,
        reason = "A missing fixture entry fails this exact-shape check"
    )]
    #[expect(
        clippy::panic,
        reason = "An unexpected startup outcome should fail the test with its diagnostic"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn staged_oci_config_rewrites_rootless_mapping_host_ids() {
        use std::os::unix::fs::MetadataExt as _;

        let process_env = inner_gateway_process_env_from_lookup(|name| {
            Ok(required_inner_gateway_env_source()
                .get(name)
                .map(|value| (*value).to_owned()))
        })
        .unwrap();
        let packaged_bundle = tempfile::tempdir().unwrap();
        fs::create_dir(packaged_bundle.path().join("rootfs")).unwrap();
        let outer_metadata = fs::metadata(packaged_bundle.path()).unwrap();
        let outer_uid = outer_metadata.uid();
        let outer_group_id = outer_metadata.gid();
        let container_id: i32 = 0xFFFC;
        let mapping_size: i32 = 1;
        fs::write(
            packaged_bundle.path().join("config.json"),
            serde_json::json!({
                "ociVersion": "1.0.2",
                "process": { "env": [] },
                "root": { "path": "rootfs", "readonly": true },
                "linux": {
                    "uidMappings": [{ "containerID": container_id, "hostID": container_id, "size": mapping_size }],
                    "gidMappings": [{ "containerID": container_id, "hostID": container_id, "size": mapping_size }]
                }
            })
            .to_string(),
        )
        .unwrap();
        let stage_parent = tempfile::tempdir().unwrap();
        let stage_destination = stage_parent.path().join("auto-review-oci-stage");

        let staged_bundle = stage_embedded_oci_gateway_bundle_at_path(
            packaged_bundle.path(),
            &stage_destination,
            &process_env,
        )
        .unwrap_or_else(|diagnostic| panic!("staged config should be produced: {diagnostic:?}"));
        let staged_config = fs::read_to_string(staged_bundle.join("config.json")).unwrap();
        let staged: serde_json::Value = serde_json::from_str(&staged_config).unwrap();

        assert_eq!(
            staged["linux"]["uidMappings"][0]["containerID"],
            container_id
        );
        assert_eq!(staged["linux"]["uidMappings"][0]["hostID"], outer_uid);
        assert_eq!(
            staged["linux"]["gidMappings"][0]["containerID"],
            container_id
        );
        assert_eq!(staged["linux"]["gidMappings"][0]["hostID"], outer_group_id);
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "Keep bundle setup and all assertions in one staging scenario"
    )]
    #[expect(
        clippy::create_dir,
        reason = "The fixture parent already exists; an existing child directory should fail setup"
    )]
    #[expect(
        clippy::indexing_slicing,
        reason = "A missing fixture entry fails this exact-shape check"
    )]
    #[expect(
        clippy::panic,
        reason = "An unexpected startup outcome should fail the test with its diagnostic"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn staged_oci_bundle_materializes_config_and_runtime_command_points_at_stage() {
        use std::os::unix::fs::PermissionsExt as _;

        let mut source = required_inner_gateway_env_source();
        source.insert("LLM_API_KEY", "llm-api-key-value-that-must-not-leak");
        let process_env = inner_gateway_process_env_from_lookup(|name| {
            Ok(source.get(name).map(|value| (*value).to_owned()))
        })
        .unwrap();
        let packaged_bundle = tempfile::tempdir().unwrap();
        let packaged_rootfs = packaged_bundle.path().join("rootfs");
        fs::create_dir(&packaged_rootfs).unwrap();
        fs::create_dir_all(packaged_rootfs.join("etc/auto-review")).unwrap();
        let packaged_restrictive_dir = packaged_rootfs.join("etc/auto-review/restrictive-sentinel");
        fs::create_dir(&packaged_restrictive_dir).unwrap();
        fs::write(
            packaged_restrictive_dir.join("child-sentinel.txt"),
            "packaged restrictive child\n",
        )
        .unwrap();
        fs::set_permissions(&packaged_restrictive_dir, fs::Permissions::from_mode(0o555)).unwrap();
        fs::write(
            packaged_rootfs.join("etc/auto-review/rootfs-sentinel.txt"),
            "packaged rootfs sentinel\n",
        )
        .unwrap();
        fs::write(
            packaged_bundle.path().join("config.json"),
            serde_json::json!({
                "ociVersion": "1.0.2",
                "process": { "env": ["UNRELATED_TOKEN=ambient-token-must-not-propagate"] },
                "root": { "path": "rootfs", "readonly": true }
            })
            .to_string(),
        )
        .unwrap();
        let stage_parent = tempfile::tempdir().unwrap();
        let stage_destination = stage_parent.path().join("auto-review-oci-stage");

        let staged_bundle = stage_embedded_oci_gateway_bundle_at_path(
            packaged_bundle.path(),
            &stage_destination,
            &process_env,
        )
        .unwrap_or_else(|diagnostic| panic!("staged bundle should be created: {diagnostic:?}"));

        assert_eq!(staged_bundle, stage_destination);
        assert!(
            staged_bundle.join("config.json").is_file(),
            "staged bundle must contain generated config.json"
        );
        assert!(
            staged_bundle.join("rootfs").exists(),
            "staged bundle must contain or link the packaged rootfs"
        );
        let staged_rootfs_metadata = fs::symlink_metadata(staged_bundle.join("rootfs")).unwrap();
        assert!(
            staged_rootfs_metadata.is_dir() && !staged_rootfs_metadata.file_type().is_symlink(),
            "staged rootfs must be an ephemeral writable directory, not a symlink to the packaged rootfs"
        );
        assert_eq!(
            fs::read_to_string(staged_bundle.join("rootfs/etc/auto-review/rootfs-sentinel.txt"))
                .unwrap(),
            "packaged rootfs sentinel\n",
            "staged rootfs must contain packaged sentinel content"
        );
        assert_eq!(
            fs::read_to_string(
                staged_bundle
                    .join("rootfs/etc/auto-review/restrictive-sentinel/child-sentinel.txt")
            )
            .unwrap(),
            "packaged restrictive child\n",
            "staged restrictive directory must contain packaged child content"
        );
        let packaged_restrictive_mode = fs::metadata(&packaged_restrictive_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let staged_restrictive_mode =
            fs::metadata(staged_bundle.join("rootfs/etc/auto-review/restrictive-sentinel"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
        assert_eq!(
            staged_restrictive_mode, packaged_restrictive_mode,
            "staged rootfs directory modes must preserve packaged permission constraints"
        );
        let staged_config = fs::read_to_string(staged_bundle.join("config.json")).unwrap();
        assert!(staged_config.contains("WEBHOOK_SECRET=webhook-secret-value-that-must-not-leak"));
        assert!(!staged_config.contains("UNRELATED_TOKEN"));

        let command = build_packaged_oci_runtime_command(
            Path::new("/nix/store/test-embedded-youki-runtime/bin/youki"),
            &staged_bundle,
        );

        assert!(command.clear_ambient_env);
        assert_runtime_env_is_limited_to_rootless_session_allowlist(&command.env);
        assert_eq!(command.args.len(), 4);
        assert_eq!(
            &command.args[..3],
            &[
                PathBuf::from("run"),
                PathBuf::from("--bundle"),
                staged_bundle,
            ]
        );
        let container_id = command.args[3].to_string_lossy();
        assert!(
            container_id.starts_with("auto-review-gateway-"),
            "OCI runtime container id should remain observable, got {container_id}"
        );
    }

    #[test]
    #[expect(
        clippy::create_dir,
        reason = "The fixture parent already exists; an existing child directory should fail setup"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn staged_oci_bundle_failure_after_stage_creation_cleans_staged_bundle_and_partial_secret_config(
    ) {
        let process_env = inner_gateway_process_env_from_lookup(|name| {
            Ok(required_inner_gateway_env_source()
                .get(name)
                .map(|value| (*value).to_owned()))
        })
        .unwrap();
        let packaged_bundle = tempfile::tempdir().unwrap();
        fs::create_dir(packaged_bundle.path().join("rootfs")).unwrap();
        let stage_parent = tempfile::tempdir().unwrap();
        let staged_bundle = stage_parent
            .path()
            .join("secret-stage-parent-that-must-not-leak");

        let diagnostic = stage_embedded_oci_gateway_bundle_at_path(
            packaged_bundle.path(),
            &staged_bundle,
            &process_env,
        )
        .unwrap_err();
        let message = format!("{diagnostic:?}");

        assert!(
            message.contains("staged OCI") || message.contains("config"),
            "staging failure diagnostic should identify staged OCI config handling, got: {message}"
        );
        assert!(
            !message.contains("webhook-secret-value-that-must-not-leak")
                && !message.contains("secret-stage-parent-that-must-not-leak")
                && !message.contains(&staged_bundle.display().to_string()),
            "staging failure diagnostic must not leak secret-bearing values or raw stage paths, got: {message}"
        );
        assert!(
            !staged_bundle.exists() && !staged_bundle.join("config.json").exists(),
            "failed staged OCI setup must clean staged bundle directory and partial secret-bearing config.json"
        );
    }

    #[test]
    #[expect(
        clippy::create_dir,
        reason = "The fixture parent already exists; an existing child directory should fail setup"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn staged_oci_bundle_config_write_failure_cleans_stage_and_redacts_public_diagnostic() {
        let process_env = inner_gateway_process_env_from_lookup(|name| {
            Ok(required_inner_gateway_env_source()
                .get(name)
                .map(|value| (*value).to_owned()))
        })
        .unwrap();
        let packaged_bundle = tempfile::tempdir().unwrap();
        fs::create_dir(packaged_bundle.path().join("rootfs")).unwrap();
        fs::write(
            packaged_bundle.path().join("config.json"),
            serde_json::json!({
                "ociVersion": "1.0.2",
                "process": { "env": [] },
                "root": { "path": "rootfs", "readonly": true }
            })
            .to_string(),
        )
        .unwrap();
        let stage_parent = tempfile::tempdir().unwrap();
        let staged_bundle = stage_parent
            .path()
            .join("stage-dir-secret-path-that-must-not-leak");

        let diagnostic = stage_embedded_oci_gateway_bundle_at_path_with_config_writer(
            packaged_bundle.path(),
            &staged_bundle,
            &process_env,
            |_path, _bytes| {
                Err(io::Error::other(
                    "write denied for /run/secrets/ar-token at stage-dir-secret-path-that-must-not-leak",
                ))
            },
        )
        .unwrap_err();

        let public = diagnostic.public_detail();
        assert!(
            !public.contains("/run/secrets/ar-token")
                && !public.contains("stage-dir-secret-path-that-must-not-leak"),
            "public write-failure diagnostic must redact secret/path detail, got: {public}"
        );
        assert!(
            !staged_bundle.exists() && !staged_bundle.join("config.json").exists(),
            "failed staged OCI config write must clean staged bundle and any partial config.json"
        );
    }

    #[test]
    #[expect(
        clippy::create_dir,
        reason = "The fixture parent already exists; an existing child directory should fail setup"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn staged_oci_bundle_partial_config_write_failure_removes_partial_config() {
        let process_env = inner_gateway_process_env_from_lookup(|name| {
            Ok(required_inner_gateway_env_source()
                .get(name)
                .map(|value| (*value).to_owned()))
        })
        .unwrap();
        let packaged_bundle = tempfile::tempdir().unwrap();
        fs::create_dir(packaged_bundle.path().join("rootfs")).unwrap();
        fs::write(
            packaged_bundle.path().join("config.json"),
            serde_json::json!({
                "ociVersion": "1.0.2",
                "process": { "env": [] },
                "root": { "path": "rootfs", "readonly": true }
            })
            .to_string(),
        )
        .unwrap();
        let stage_parent = tempfile::tempdir().unwrap();
        let staged_bundle = stage_parent
            .path()
            .join("stage-dir-secret-partial-config-that-must-not-leak");

        let diagnostic = stage_embedded_oci_gateway_bundle_at_path_with_config_writer(
            packaged_bundle.path(),
            &staged_bundle,
            &process_env,
            |path, _bytes| {
                fs::write(path, "WEBHOOK_SECRET=partial-secret-that-must-be-removed")?;
                Err(io::Error::other(
                    "partial write failed for /run/secrets/ar-token",
                ))
            },
        )
        .unwrap_err();

        let public = diagnostic.public_detail();
        assert!(
            !public.contains("/run/secrets/ar-token")
                && !public.contains("partial-secret-that-must-be-removed"),
            "public partial-write diagnostic must redact secret/path detail, got: {public}"
        );
        assert!(
            !staged_bundle.exists() && !staged_bundle.join("config.json").exists(),
            "failed staged OCI config write must remove any partial secret-bearing config.json"
        );
    }

    #[test]
    fn oci_setup_public_detail_fully_redacts_secret_path_suffix_and_keeps_safe_context() {
        let diagnostic = OciSetupDiagnostic::new(
            "bootstrap failed reading /run/secrets/production-webhook-secret; exit status: 42",
        );

        let public = diagnostic.public_detail();
        assert!(
            !public.contains("/run/secrets/production-webhook-secret")
                && !public.contains("production-webhook-secret"),
            "public diagnostic must fully redact secret path token including suffix, got: {public}"
        );
        assert!(
            public.contains("exit status: 42"),
            "public diagnostic should preserve non-sensitive exit status context, got: {public}"
        );
    }

    #[test]
    #[expect(
        clippy::indexing_slicing,
        reason = "A missing fixture entry fails this exact-shape check"
    )]
    #[expect(
        clippy::panic,
        reason = "An unexpected startup outcome should fail the test with its diagnostic"
    )]
    fn packaged_oci_runtime_success_executes_packaged_runtime_against_packaged_bundle() {
        let packaged_inputs = EmbeddedOciGatewayInputs {
            bundle_path: Path::new("/nix/store/test-ar-gateway-embedded-oci-rootfs"),
            runtime_path: Path::new("/nix/store/test-embedded-youki-runtime"),
        };
        let mut observed_commands = Vec::new();

        let launch_attempts: usize = 2;
        for _ in 0..launch_attempts {
            let outcome = execute_packaged_oci_runtime_with_executor(packaged_inputs, |command| {
                observed_commands.push((command.program.clone(), command.args.clone()));

                Ok(())
            })
            .unwrap_or_else(|diagnostic| {
                panic!(
                    "successful fake OCI runtime execution should finish the outer launcher, got setup diagnostic: {diagnostic:?}"
                )
            });

            assert_eq!(outcome, GatewayLaunchOutcome::OuterLauncherFinished);
        }

        assert_eq!(observed_commands.len(), 2);

        let first_args = &observed_commands[0].1;
        let second_args = &observed_commands[1].1;

        for observed in &observed_commands {
            let (observed_runtime, observed_args) = (&observed.0, &observed.1);
            assert_eq!(
                observed_runtime.as_path(),
                packaged_inputs.runtime_path,
                "OCI execution must use the packaged runtime binary"
            );
            assert_eq!(
                &observed_args[..3],
                &[
                    PathBuf::from("run"),
                    PathBuf::from("--bundle"),
                    packaged_inputs.bundle_path.to_path_buf(),
                ],
                "OCI execution must use the youki-compatible shape: run --bundle <bundle> <container-id>"
            );
        }

        assert_eq!(
            first_args.len(),
            4,
            "OCI execution must pass exactly one container id after run --bundle <bundle>"
        );
        assert_eq!(
            second_args.len(),
            4,
            "OCI execution must pass exactly one container id after run --bundle <bundle>"
        );
        let first_container_id = first_args[3].to_string_lossy();
        let second_container_id = second_args[3].to_string_lossy();
        assert!(
            first_container_id.starts_with("auto-review-gateway-"),
            "first packaged OCI launch must use an observable auto-review-gateway-* container id, got {first_container_id}"
        );
        assert!(
            second_container_id.starts_with("auto-review-gateway-"),
            "second packaged OCI launch must use an observable auto-review-gateway-* container id, got {second_container_id}"
        );
        for container_id in [&first_container_id, &second_container_id] {
            let suffix = container_id
                .strip_prefix("auto-review-gateway-")
                .unwrap_or_default();
            let components = suffix.split('-').collect::<Vec<_>>();
            assert!(
                components.len() >= 3 && components.iter().all(|component| !component.is_empty()),
                "packaged OCI container id must include restart-safe per-launch entropy in addition to pid and sequence, got {container_id}"
            );
        }
        assert_ne!(
            first_container_id, second_container_id,
            "repeated packaged OCI launches must use unique observable container ids"
        );
    }

    #[test]
    #[expect(
        clippy::create_dir,
        reason = "The fixture parent already exists; an existing child directory should fail setup"
    )]
    #[expect(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    #[expect(
        clippy::indexing_slicing,
        reason = "A missing fixture entry fails this exact-shape check"
    )]
    #[expect(
        clippy::panic,
        reason = "An unexpected startup outcome should fail the test with its diagnostic"
    )]
    fn packaged_oci_runtime_with_staged_bundle_removes_secret_config_after_restrictive_rootfs_success(
    ) {
        use std::os::unix::fs::PermissionsExt as _;

        let mut source = required_inner_gateway_env_source();
        source.insert("LLM_API_KEY", "llm-api-key-value-that-must-not-leak");
        let process_env = inner_gateway_process_env_from_lookup(|name| {
            Ok(source.get(name).map(|value| (*value).to_owned()))
        })
        .unwrap();
        let packaged_bundle = tempfile::tempdir().unwrap();
        let packaged_rootfs = packaged_bundle.path().join("rootfs");
        fs::create_dir(&packaged_rootfs).unwrap();
        let packaged_restrictive_dir = packaged_rootfs.join("restrictive-non-empty");
        fs::create_dir(&packaged_restrictive_dir).unwrap();
        fs::write(packaged_restrictive_dir.join("child.txt"), "child\n").unwrap();
        fs::set_permissions(&packaged_restrictive_dir, fs::Permissions::from_mode(0o555)).unwrap();
        fs::write(
            packaged_bundle.path().join("config.json"),
            serde_json::json!({
                "ociVersion": "1.0.2",
                "process": { "env": ["UNRELATED_TOKEN=ambient-token-must-not-propagate"] },
                "root": { "path": "rootfs", "readonly": true }
            })
            .to_string(),
        )
        .unwrap();
        let inputs = EmbeddedOciGatewayInputs {
            bundle_path: packaged_bundle.path(),
            runtime_path: Path::new("/nix/store/test-embedded-youki-runtime/bin/youki"),
        };
        let observed_staged_bundle = RefCell::new(None::<PathBuf>);

        let outcome =
            execute_packaged_oci_runtime_with_staged_bundle(inputs, &process_env, |command| {
                let staged_bundle = command.args[2].clone();
                let staged_config = fs::read_to_string(staged_bundle.join("config.json"))
                    .unwrap_or_else(|error| {
                        panic!(
                            "fake executor should see staged secret-bearing config.json: {error}"
                        )
                    });
                assert!(
                    staged_config
                        .contains("WEBHOOK_SECRET=webhook-secret-value-that-must-not-leak"),
                    "staged config should carry inner gateway secret-bearing env"
                );
                assert!(
                    staged_bundle
                        .join("rootfs/restrictive-non-empty/child.txt")
                        .is_file(),
                    "staged rootfs should contain the restrictive non-empty directory child"
                );
                assert_eq!(
                    fs::metadata(staged_bundle.join("rootfs/restrictive-non-empty"))
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o555,
                    "staged rootfs should preserve the restrictive directory mode before cleanup"
                );
                *observed_staged_bundle.borrow_mut() = Some(staged_bundle);

                Ok(())
            })
            .unwrap_or_else(|diagnostic| {
                panic!("successful fake OCI runtime should finish outer launcher: {diagnostic:?}")
            });
        fs::set_permissions(&packaged_restrictive_dir, fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(outcome, GatewayLaunchOutcome::OuterLauncherFinished);
        let staged_bundle = observed_staged_bundle
            .into_inner()
            .expect("fake executor should capture staged bundle path");
        assert!(
            !staged_bundle.join("config.json").exists() && !staged_bundle.exists(),
            "successful packaged OCI execution must remove the staged secret-bearing bundle/config even when rootfs contains a restrictive non-empty directory; left behind: {}",
            staged_bundle.display()
        );
    }

    #[test]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn packaged_oci_runtime_command_clears_ambient_env_without_gateway_env_passthrough() {
        let packaged_inputs = EmbeddedOciGatewayInputs {
            bundle_path: Path::new("/nix/store/test-ar-gateway-embedded-oci-rootfs"),
            runtime_path: Path::new("/nix/store/test-embedded-youki-runtime"),
        };

        execute_packaged_oci_runtime_with_executor(packaged_inputs, |command| {
            assert!(
                command.clear_ambient_env,
                "OCI runtime command must clear the ambient process environment"
            );
            assert_runtime_env_is_limited_to_rootless_session_allowlist(&command.env);

            Ok(())
        })
        .unwrap();
    }

    #[test]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn packaged_oci_runtime_failure_diagnostic_omits_secret_bearing_command_paths() {
        let packaged_inputs = EmbeddedOciGatewayInputs {
            bundle_path: Path::new(
                "/nix/store/test-ar-gateway-embedded-oci-rootfs-/run/secrets/ar-token",
            ),
            runtime_path: Path::new("/nix/store/test-embedded-youki-runtime-/run/secrets/ar-token"),
        };

        let diagnostic = execute_packaged_oci_runtime_with_executor(packaged_inputs, |_command| {
            Err(OciSetupDiagnostic::new(
                "runtime failure while using /run/secrets/ar-token and secret-bearing-runtime-path",
            ))
        })
        .unwrap_err();
        let message = format!("{diagnostic:?}");

        assert!(
            message.contains("runtime") || message.contains("OCI"),
            "runtime failure diagnostic should identify the failing subsystem, got: {message}"
        );
        assert!(
            !message.contains("secret-bearing")
                && !message.contains("ar-token")
                && !message.contains("/run/secrets"),
            "runtime failure diagnostic must not leak raw secret-bearing paths, got: {message}"
        );
    }

    #[test]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn execute_packaged_oci_runtime_with_executor_preserves_sanitized_executor_context() {
        let packaged_inputs = EmbeddedOciGatewayInputs {
            bundle_path: Path::new(
                "/nix/store/test-ar-gateway-embedded-oci-rootfs-/run/secrets/ar-token",
            ),
            runtime_path: Path::new("/nix/store/test-embedded-youki-runtime-/run/secrets/ar-token"),
        };

        let diagnostic = execute_packaged_oci_runtime_with_executor(packaged_inputs, |_command| {
            Err(OciSetupDiagnostic::new(
                "runtime spawn failed: kind=spawn status=exit status: 42 path=/run/secrets/ar-token secret-bearing-runtime-path",
            ))
        })
        .unwrap_err();
        let message = format!("{diagnostic}");

        assert!(
            message.contains("kind=spawn") && message.contains("exit status: 42"),
            "runtime failure diagnostic should preserve sanitized executor context, got: {message}"
        );
        assert!(
            !message.contains("secret-bearing")
                && !message.contains("ar-token")
                && !message.contains("/run/secrets"),
            "runtime failure diagnostic must still redact secret-bearing details, got: {message}"
        );
    }

    #[test]
    #[expect(
        clippy::panic,
        reason = "An unexpected startup outcome should fail the test with its diagnostic"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn launcher_decision_trueish_bare_values_skip_oci_preparation() {
        for bare in ["1", "true", "yes", "on", " TRUE ", "Yes", "On"] {
            let outcome = select_gateway_launcher(
                GatewayLauncherEnvValues {
                    bare: Some(bare),
                    external_isolation: None,
                },
                || panic!("true-ish AR_GATEWAY_BARE={bare:?} must skip OCI preparation"),
            )
            .unwrap();

            assert_eq!(outcome, GatewayLaunchOutcome::ContinueInProcess);
        }
    }

    #[test]
    #[expect(
        clippy::panic,
        reason = "An unexpected startup outcome should fail the test with its diagnostic"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn explicit_bare_launcher_selection_emits_prominent_warning() {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let subscriber = CapturingSubscriber {
            events: Arc::clone(&captured),
        };

        with_default(subscriber, || {
            select_gateway_launcher(
                GatewayLauncherEnvValues {
                    bare: Some("true"),
                    external_isolation: None,
                },
                || panic!("explicit bare mode must skip OCI preparation"),
            )
            .unwrap();
        });

        let messages = captured_messages(&captured);
        assert!(
            messages
                .iter()
                .any(|message| message == explicit_bare_gateway_mode_warning()),
            "select_gateway_launcher must emit the explicit bare warning; captured messages: {messages:?}"
        );
    }

    #[test]
    fn explicit_bare_gateway_mode_warning_names_limited_controls_without_isolation_claim() {
        let warning = explicit_bare_gateway_mode_warning();
        let lower = warning.to_ascii_lowercase();

        assert!(
            lower.contains("warning") || lower.contains("caution"),
            "bare gateway mode notice must be prominent, got: {warning}"
        );
        assert!(
            lower.contains("bare"),
            "bare gateway mode notice should name the selected mode, got: {warning}"
        );
        assert!(
            lower.contains("only application-level controls"),
            "bare gateway mode notice must say only application-level controls are active, got: {warning}"
        );
        assert!(
            lower.contains("not container-equivalent isolation"),
            "bare gateway mode notice must not imply container-equivalent isolation, got: {warning}"
        );
        assert!(
            !lower.contains("container-equivalent isolation is active"),
            "bare gateway mode notice must not claim container-equivalent isolation is active, got: {warning}"
        );
    }

    #[test]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn launcher_decision_falseish_bare_values_prepare_oci() {
        for bare in ["0", "false", "no", "off", " FALSE ", "No", "Off"] {
            let mut prepared_oci = false;

            let outcome = select_gateway_launcher(
                GatewayLauncherEnvValues {
                    bare: Some(bare),
                    external_isolation: None,
                },
                || {
                    prepared_oci = true;
                    Ok(GatewayLaunchOutcome::OuterLauncherFinished)
                },
            )
            .unwrap();

            assert_eq!(outcome, GatewayLaunchOutcome::OuterLauncherFinished);

            assert!(
                prepared_oci,
                "false-ish AR_GATEWAY_BARE={bare:?} must call OCI preparation"
            );
        }
    }

    #[test]
    #[expect(
        clippy::panic,
        reason = "An unexpected startup outcome should fail the test with its diagnostic"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn external_container_isolation_continues_without_bare_warning_or_oci_preparation() {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let subscriber = CapturingSubscriber {
            events: Arc::clone(&captured),
        };

        let outcome = with_default(subscriber, || {
            select_gateway_launcher(
                GatewayLauncherEnvValues {
                    bare: None,
                    external_isolation: Some("container"),
                },
                || panic!("external container isolation should not prepare embedded OCI"),
            )
        })
        .unwrap();

        assert_eq!(outcome, GatewayLaunchOutcome::ContinueInProcess);
        let messages = captured_messages(&captured);
        assert!(
            messages
                .iter()
                .any(|message| message.contains("external container isolation marker")),
            "external container isolation must emit an auditable startup posture log; captured messages: {messages:?}"
        );
        assert!(
            messages
                .iter()
                .all(|message| message != explicit_bare_gateway_mode_warning()),
            "external container isolation must not emit explicit bare-mode warnings"
        );
    }

    #[test]
    #[expect(
        clippy::panic,
        reason = "An unexpected startup outcome should fail the test with its diagnostic"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn launcher_decision_rejects_unrecognized_bare_opt_out_without_preparing_oci() {
        let err = select_gateway_launcher(
            GatewayLauncherEnvValues {
                bare: Some("maybe-/run/secrets/ar-token"),
                external_isolation: None,
            },
            || panic!("unrecognized AR_GATEWAY_BARE value must fail before OCI preparation"),
        )
        .unwrap_err();
        let message = err.to_string();

        assert!(
            message.contains("AR_GATEWAY_BARE"),
            "unrecognized bare opt-out error should name AR_GATEWAY_BARE, got: {message}"
        );
        assert!(
            !message.contains("maybe-/run/secrets/ar-token")
                && !message.contains("ar-token")
                && !message.contains("/run/secrets"),
            "unrecognized bare opt-out error must not echo raw env values, got: {message}"
        );
    }

    #[test]
    #[expect(
        clippy::panic,
        reason = "An unexpected startup outcome should fail the test with its diagnostic"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn startup_options_bare_true_selects_explicit_bare_when_env_unset() {
        select_gateway_launcher_for_startup_options(
            StartupOptions { bare: true },
            GatewayLauncherEnvValues {
                bare: None,
                external_isolation: None,
            },
            || panic!("CLI --bare must skip OCI preparation when AR_GATEWAY_BARE is unset"),
        )
        .unwrap();
    }

    #[test]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn startup_options_bare_false_with_env_unset_uses_default_oci_path() {
        let mut prepared_oci = false;

        select_gateway_launcher_for_startup_options(
            StartupOptions { bare: false },
            GatewayLauncherEnvValues {
                bare: None,
                external_isolation: None,
            },
            || {
                prepared_oci = true;
                Ok(GatewayLaunchOutcome::OuterLauncherFinished)
            },
        )
        .unwrap();

        assert!(
            prepared_oci,
            "without CLI --bare or AR_GATEWAY_BARE, startup must fail closed through OCI setup"
        );
    }

    #[test]
    #[expect(
        clippy::panic,
        reason = "An unexpected startup outcome should fail the test with its diagnostic"
    )]
    #[expect(
        clippy::unwrap_used,
        reason = "Startup setup and the checked result must match the fixture"
    )]
    fn startup_options_reject_invalid_env_when_no_cli_bare_override_exists() {
        let err = select_gateway_launcher_for_startup_options(
            StartupOptions { bare: false },
            GatewayLauncherEnvValues {
                bare: Some("maybe-/run/secrets/ar-token"),
                external_isolation: None,
            },
            || panic!("invalid AR_GATEWAY_BARE must fail before OCI preparation"),
        )
        .unwrap_err();
        let message = err.to_string();

        assert!(
            message.contains("AR_GATEWAY_BARE"),
            "invalid env error should name AR_GATEWAY_BARE, got: {message}"
        );
        assert!(
            !message.contains("maybe-/run/secrets/ar-token")
                && !message.contains("ar-token")
                && !message.contains("/run/secrets"),
            "invalid env error must not echo raw env values, got: {message}"
        );
    }
}
