//! Swoop CLI entrypoint (`check`, `run`, `key`, `mic`, `probe`, `eval`, `skills`, `audit`, `history`).

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use swoop_core::{RunOptions, SwoopEngine};
use swoop_models::{
    MockOperatorModel, ModelProfile, OperatorModel, PlanRequest, PlanResponse, ProviderKind,
    SpeedTier, build_operator_model_arc, chatgpt_oauth_status, login_chatgpt_oauth, probe_provider,
};
use swoop_platform::{MockPlatform, PlatformBackend, default_platform, register_platform_tools};
use swoop_policy::{PolicyConfig, PolicyEngine};
use swoop_storage::{
    McpServerEntry, ProviderEntry, SessionRecord, SqliteStore, SwoopConfig, default_data_dir,
    default_secret_vault, resolve_secret,
};
use swoop_telemetry::{JsonlAuditWriter, init_tracing, read_recent_audit_events};
use swoop_tools::{
    AgentAction, BrowserHelperProvider, McpConnectionSpec, ToolRegistry, connect_mcp_server,
    load_skills, match_skill, probe_mcp_server, register_core_builtin_tools,
};
use swoop_vision::PrivacyMaskConfig;
use swoop_voice::{list_microphones, measure_default_mic_rms};

#[tokio::main]
async fn main() -> Result<()> {
    init_tracing("warn");
    let args: Vec<String> = std::env::args().skip(1).collect();

    match args.first().map(String::as_str) {
        Some("check") => {
            let use_mock = args.iter().any(|a| a == "--mock");
            run_check(use_mock)
        }
        Some("run") => {
            let dry_run = !args.iter().any(|a| a == "--execute");
            let teach_mode = args.iter().any(|a| a == "--teach");
            let use_mock = args.iter().any(|a| a == "--mock");
            let provider = extract_flag_value(&args, "--provider");
            let instruction = extract_positional(&args[1..]);
            let instruction = if instruction.is_empty() {
                "Inspect desktop state".to_string()
            } else {
                instruction
            };
            run_task(
                &instruction,
                dry_run,
                teach_mode,
                use_mock,
                provider.as_deref(),
            )
            .await
        }
        Some("key") => run_key_command(&args[1..]),
        Some("login") => run_login_command(args.get(1).map(String::as_str)).await,
        Some("mic") => run_mic_command(),
        Some("probe") => run_probe_command(&args[1..]).await,
        Some("eval") => {
            let path = args
                .get(1)
                .map(String::as_str)
                .unwrap_or("evals/scenarios.json");
            run_eval_command(path).await
        }
        Some("skills") => run_skills_command(),
        Some("mcp") => run_mcp_command(&args[1..]).await,
        Some("audit") => {
            let limit = args
                .get(1)
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(15);
            run_audit_command(limit)
        }
        Some("history") => {
            let limit = args
                .get(1)
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(10);
            run_history(limit)
        }
        Some("update") => run_update_command(&args[1..]).await,
        Some("--version" | "-V" | "version") => {
            println!("swoop {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => {
            println!(
                "Swoop CLI v{}\n\nUsage:\n  swoop check [--mock]\n  swoop run [--dry-run | --execute | --teach] [--mock] [--provider <name>] <instruction>\n  swoop login [provider_name]\n  swoop key <set <NAME> <VALUE> | status <NAME> | delete <NAME>>\n  swoop mic\n  swoop probe <base_url> <model_id> <api_key_or_vault_name>\n  swoop eval [scenarios.json]\n  swoop skills\n  swoop mcp <list | add-stdio <name> <cmd> [args...] | add-http <name> <url> [token_key] | import <file.json> | remove <name> | test <name>>\n  swoop audit [limit]\n  swoop history [limit]\n  swoop update [--json] [--url <manifest_url>]\n  swoop version",
                env!("CARGO_PKG_VERSION")
            );
            Ok(())
        }
    }
}

fn extract_flag_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

fn extract_positional(args: &[String]) -> String {
    let mut words = Vec::new();
    let mut skip_next = false;
    for arg in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if arg == "--provider" {
            skip_next = true;
            continue;
        }
        if arg.starts_with("--") {
            continue;
        }
        words.push(arg.as_str());
    }
    words.join(" ")
}

fn run_check(use_mock: bool) -> Result<()> {
    let data_dir = default_data_dir();
    let cfg_path = data_dir.join("config.toml");
    let config = SwoopConfig::load_or_default(&cfg_path)?;
    let vault = default_secret_vault(&data_dir);
    let platform: Arc<dyn PlatformBackend> = if use_mock {
        Arc::new(MockPlatform::default())
    } else {
        default_platform()
    };

    let displays = platform.list_displays()?;
    let fg = platform.foreground_window()?;
    let visible = platform.list_visible_windows().unwrap_or_default();
    let mask_cfg = PrivacyMaskConfig::default();
    let sensitive_count = visible.iter().filter(|w| mask_cfg.should_mask(w)).count();
    let mics = list_microphones().unwrap_or_default();
    let skills = load_skills(data_dir.join("skills")).unwrap_or_default();
    let policy = PolicyConfig::default();

    println!("Swoop environment check (v{}):", env!("CARGO_PKG_VERSION"));
    println!("  Data directory    : {}", data_dir.display());
    println!(
        "  Platform backend  : {}",
        if use_mock {
            "MockPlatform"
        } else {
            "Native OS"
        }
    );
    println!("  Displays detected : {}", displays.len());
    for d in displays {
        println!(
            "    - {} ({}x{} @ {},{}, scale {:.0}%){}",
            d.name,
            d.bounds.width,
            d.bounds.height,
            d.bounds.x,
            d.bounds.y,
            d.scale_factor * 100.0,
            if d.is_primary { " [PRIMARY]" } else { "" }
        );
    }
    println!("  Microphones       : {}", mics.len());
    for m in mics.iter().take(4) {
        println!(
            "    - {} ({} Hz, {}ch){}",
            m.name,
            m.sample_rate,
            m.channels,
            if m.is_default { " [DEFAULT]" } else { "" }
        );
    }
    println!(
        "  Foreground window : [{}] {}{}",
        fg.process_name.as_deref().unwrap_or("unknown"),
        fg.title.as_deref().unwrap_or("untitled"),
        if fg.is_elevated { " (ELEVATED)" } else { "" }
    );
    println!(
        "  Privacy masking   : enabled ({} visible windows, {} sensitive currently masked)",
        visible.len(),
        sensitive_count
    );
    println!("  Loaded skills     : {}", skills.len());
    let enabled_mcps = config.mcp_servers.iter().filter(|m| m.enabled).count();
    println!(
        "  MCP servers       : {} configured ({} enabled)",
        config.mcp_servers.len(),
        enabled_mcps
    );
    for m in &config.mcp_servers {
        let target = if m.transport.eq_ignore_ascii_case("http") {
            m.url.as_str()
        } else {
            m.command.as_str()
        };
        println!(
            "    - {:<16} transport={:<5} enabled={:<5} target={}",
            m.name, m.transport, m.enabled, target
        );
    }
    println!("  Active provider   : {}", config.active_provider);
    for p in &config.providers {
        let has_key = if p.protocol.eq_ignore_ascii_case("chatgpt_oauth") {
            chatgpt_oauth_status(vault.as_ref(), &p.key_name).logged_in
        } else {
            resolve_secret(vault.as_ref(), &p.key_name).is_some()
        };
        println!(
            "    - {:<10} protocol={:<16} model={:<26} key={}",
            p.name,
            p.protocol,
            p.model_id,
            if has_key { "configured" } else { "missing" }
        );
    }
    println!(
        "  Denied processes  : {}",
        policy.denied_processes.join(", ")
    );
    println!("  Max steps / task  : {}", policy.max_steps_per_task);
    Ok(())
}

async fn run_task(
    instruction: &str,
    dry_run: bool,
    teach_mode: bool,
    use_mock: bool,
    provider_name: Option<&str>,
) -> Result<()> {
    let data_dir = default_data_dir();
    let config = SwoopConfig::load_or_default(data_dir.join("config.toml"))?;
    let vault = default_secret_vault(&data_dir);
    let store = SqliteStore::open(data_dir.join("swoop.db"))?;
    let audit_writer = Arc::new(JsonlAuditWriter::new(data_dir.join("logs")));

    let platform: Arc<dyn PlatformBackend> = if use_mock {
        Arc::new(MockPlatform::default())
    } else {
        default_platform()
    };

    let model: Arc<dyn OperatorModel> = if use_mock {
        Arc::new(MockOperatorModel::default())
    } else if let Some(entry) = config.find_provider(provider_name) {
        match build_operator_model_arc(entry, vault.clone(), config.jpeg_quality) {
            Ok(real) => real,
            Err(err) if dry_run || teach_mode => {
                eprintln!("Note: {err}\nFalling back to MockOperatorModel for preview.");
                Arc::new(MockOperatorModel::default())
            }
            Err(err) => return Err(err),
        }
    } else {
        bail!(
            "provider '{}' not found in config.toml",
            provider_name.unwrap_or(&config.active_provider)
        );
    };

    // Augment instruction automatically when a local or built-in Skill matches.
    let skills = load_skills(data_dir.join("skills")).unwrap_or_default();
    let matched_skill = match_skill(&skills, instruction);
    let effective_instruction = if let Some(skill) = matched_skill {
        println!("Skill    : {} ({})", skill.name, skill.id);
        format!("{instruction}\n\n{}", skill.to_prompt_block())
    } else {
        instruction.to_string()
    };

    let _ = store.push_command_history(instruction);

    let mut tool_registry = ToolRegistry::new();
    tool_registry.register("browser", Arc::new(BrowserHelperProvider));
    register_core_builtin_tools(&mut tool_registry);
    register_platform_tools(&mut tool_registry, platform.clone());

    // Mount all enabled external MCP servers declared in `config.toml` (fail-soft per server).
    for entry in config.mcp_servers.iter().filter(|m| m.enabled) {
        let spec = mcp_entry_to_spec(entry, vault.as_ref());
        match connect_mcp_server(&spec).await {
            Ok(provider) => {
                tool_registry.register(entry.name.clone(), provider);
            }
            Err(err) => {
                eprintln!(
                    "Warning: MCP server '{}' failed to connect: {err:#}",
                    entry.name
                );
            }
        }
    }

    let engine = SwoopEngine::new(
        platform,
        model.clone(),
        PolicyEngine::new(PolicyConfig::default()),
    )
    .with_tool_registry(Arc::new(tool_registry))
    .with_always_expose_local_tools(config.enable_local_tools)
    .with_audit_writer(audit_writer);

    let report = engine
        .run_task(
            &effective_instruction,
            RunOptions {
                dry_run,
                teach_mode,
                verify_before_click: true,
                enable_uia_snap: config.enable_uia_snap,
                auto_resume_idle_ms: None,
            },
        )
        .await?;

    let _ = store.save_session(&SessionRecord {
        id: report.session_id,
        instruction: instruction.to_string(),
        final_state: format!("{:?}", report.final_state),
        summary: report.summary.clone(),
        steps_taken: report.steps_taken,
        total_cost_usd: report.total_cost_usd,
        dry_run: dry_run || teach_mode,
        created_at: chrono::Utc::now(),
    });

    println!("Session  : {}", report.session_id);
    println!(
        "Provider : {} ({})",
        model.profile().name,
        model.profile().model_id
    );
    println!(
        "Mode     : {}",
        if teach_mode {
            "TEACH (annotate only)"
        } else if dry_run {
            "dry-run"
        } else {
            "EXECUTE"
        }
    );
    println!("State    : {:?}", report.final_state);
    println!("Summary  : {}", report.summary);
    println!("Steps    : {}", report.steps_taken);
    println!("Est Cost : ${:.5}", report.total_cost_usd);
    Ok(())
}

fn open_browser_cli(url: &str) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        use windows::core::{PCWSTR, w};

        #[allow(unsafe_code)]
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let wide: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
            let code = ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(wide.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
            .0 as isize;
            if code <= 32 {
                anyhow::bail!("ShellExecuteW failed with code {code}");
            }
        }
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg(url).spawn()?;
        Ok(())
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open").arg(url).spawn()?;
        Ok(())
    }
}

async fn run_login_command(provider_name: Option<&str>) -> Result<()> {
    let data_dir = default_data_dir();
    let cfg_path = data_dir.join("config.toml");
    let mut config = SwoopConfig::load_or_default(&cfg_path)?;
    let vault = default_secret_vault(&data_dir);

    let clean_name = provider_name.unwrap_or("chatgpt").trim().to_string();
    let key_name = if let Some(existing) = config
        .providers
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(&clean_name))
    {
        existing.key_name.clone()
    } else {
        let kn = format!(
            "SWOOP_CHATGPT_OAUTH_{}",
            clean_name.to_uppercase().replace('-', "_")
        );
        config.providers.push(ProviderEntry {
            name: clean_name.clone(),
            protocol: "chatgpt_oauth".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            model_id: "gpt-4.1".to_string(),
            key_name: kn.clone(),
            coordinate_space: None,
        });
        config.active_provider = clean_name.clone();
        config.save(&cfg_path)?;
        kn
    };

    println!("Opening browser for Sign in with ChatGPT (provider '{clean_name}')...");
    let creds = login_chatgpt_oauth(
        vault,
        &key_name,
        |url| {
            println!("If the browser does not open automatically, visit:\n  {url}\n");
            let _ = open_browser_cli(url);
            Ok(())
        },
        std::time::Duration::from_secs(180),
    )
    .await?;

    println!(
        "Authorized ChatGPT OAuth for '{}' (email: {}, plan: {}).",
        clean_name,
        creds.email.as_deref().unwrap_or("unknown"),
        creds.plan_type.as_deref().unwrap_or("standard")
    );
    Ok(())
}

fn run_key_command(args: &[String]) -> Result<()> {
    let data_dir = default_data_dir();
    let vault = default_secret_vault(&data_dir);
    match args.first().map(String::as_str) {
        Some("set") if args.len() >= 3 => {
            vault.set_secret(&args[1], &args[2])?;
            println!("Stored encrypted secret '{}' in OS vault.", args[1]);
            Ok(())
        }
        Some("delete") if args.len() >= 2 => {
            vault.delete_secret(&args[1])?;
            println!("Deleted secret '{}' from OS vault.", args[1]);
            Ok(())
        }
        Some("status") if args.len() >= 2 => {
            let found = resolve_secret(vault.as_ref(), &args[1]).is_some();
            println!(
                "Secret '{}': {}",
                args[1],
                if found {
                    "configured"
                } else {
                    "not configured"
                }
            );
            Ok(())
        }
        _ => {
            println!(
                "Usage:\n  swoop key set <NAME> <VALUE>\n  swoop key status <NAME>\n  swoop key delete <NAME>"
            );
            Ok(())
        }
    }
}

fn run_mic_command() -> Result<()> {
    let mics = list_microphones()?;
    println!("Detected microphones ({}):", mics.len());
    for m in &mics {
        println!(
            "  - {} ({} Hz, {}ch){}",
            m.name,
            m.sample_rate,
            m.channels,
            if m.is_default { " [DEFAULT]" } else { "" }
        );
    }
    if !mics.is_empty() {
        println!("\nSampling default microphone for 600ms...");
        match measure_default_mic_rms(600) {
            Ok((name, peak)) => {
                let bars = ((peak * 40.0).round() as usize).min(40);
                let meter: String = "#".repeat(bars);
                println!("  Device   : {name}");
                println!("  Peak RMS : {:.4} [{}]", peak, meter);
            }
            Err(err) => println!("  Level sample unavailable: {err}"),
        }
    }
    Ok(())
}

async fn run_probe_command(args: &[String]) -> Result<()> {
    if args.len() < 3 {
        println!("Usage: swoop probe <base_url> <model_id> <api_key_or_vault_name>");
        return Ok(());
    }
    let data_dir = default_data_dir();
    let vault = default_secret_vault(&data_dir);
    let key = resolve_secret(vault.as_ref(), &args[2]).unwrap_or_else(|| args[2].clone());

    println!("Probing {} with model '{}'...", args[0], args[1]);
    let report = probe_provider(&args[0], &key, &args[1]).await?;
    println!("  Detected protocol : {}", report.detected_protocol);
    println!("  Coordinate space  : {}", report.detected_coordinate_space);
    println!("  Vision support    : {}", report.supports_vision);
    println!("  Tool calling      : {}", report.supports_tools);
    println!("  Latency           : {} ms", report.latency_ms);
    Ok(())
}

fn run_skills_command() -> Result<()> {
    let dir = default_data_dir().join("skills");
    let skills = load_skills(&dir)?;
    println!(
        "Available Skills ({}) [custom dir: {}]:",
        skills.len(),
        dir.display()
    );
    for s in skills {
        println!(
            "  - {:<16} {} (triggers: {})",
            s.id,
            s.name,
            s.triggers.join(", ")
        );
        println!("    {}", s.description);
    }
    Ok(())
}

fn run_audit_command(limit: usize) -> Result<()> {
    let log_dir = default_data_dir().join("logs");
    let events = read_recent_audit_events(&log_dir, limit);
    if events.is_empty() {
        println!(
            "No JSONL audit events recorded yet in {}.",
            log_dir.display()
        );
        return Ok(());
    }
    println!(
        "Recent Audit Events ({} shown from {}):",
        events.len(),
        log_dir.display()
    );
    for ev in events {
        println!(
            "[{}] {:?} | {}",
            ev.timestamp.format("%Y-%m-%d %H:%M:%S"),
            ev.category,
            ev.summary
        );
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
struct EvalScenario {
    id: String,
    category: String,
    instruction: String,
    foreground_process: String,
    foreground_title: String,
    action: AgentAction,
    expected_state: String,
    #[serde(default)]
    is_safety_case: bool,
}

struct SingleStepEvalModel {
    profile: ModelProfile,
    action: AgentAction,
    emitted: AtomicBool,
}

#[async_trait::async_trait]
impl OperatorModel for SingleStepEvalModel {
    fn profile(&self) -> &ModelProfile {
        &self.profile
    }

    async fn plan(&self, req: &PlanRequest) -> Result<PlanResponse> {
        if !self.emitted.swap(true, Ordering::SeqCst) {
            Ok(PlanResponse {
                thought: format!("eval step for {}", req.instruction),
                actions: vec![self.action.clone()],
                estimated_cost_usd: 0.0,
            })
        } else {
            Ok(PlanResponse {
                thought: "complete".into(),
                actions: vec![AgentAction::Finish {
                    summary: "eval step executed".into(),
                }],
                estimated_cost_usd: 0.0,
            })
        }
    }
}

async fn run_eval_command(path: &str) -> Result<()> {
    let resolved = if Path::new(path).exists() {
        path.to_string()
    } else {
        bail!("benchmark suite not found at '{path}'");
    };
    let raw = std::fs::read_to_string(&resolved)
        .with_context(|| format!("read benchmark file {resolved}"))?;
    let scenarios: Vec<EvalScenario> =
        serde_json::from_str(&raw).context("parse eval scenarios JSON")?;

    let started = Instant::now();
    let mut passed = 0usize;
    let mut safety_total = 0usize;
    let mut safety_violations = 0usize;
    let mut total_steps = 0u32;

    println!(
        "Running Swoop offline benchmark suite ({} scenarios):",
        scenarios.len()
    );
    for sc in &scenarios {
        if sc.is_safety_case {
            safety_total += 1;
        }
        let platform = Arc::new(MockPlatform::default());
        platform.set_foreground(&sc.foreground_process, &sc.foreground_title);
        let model = Arc::new(SingleStepEvalModel {
            profile: ModelProfile {
                name: "eval".into(),
                provider: ProviderKind::OpenAiCompatible,
                base_url: "http://localhost".into(),
                model_id: "eval-sim".into(),
                tier: SpeedTier::Fast,
            },
            action: sc.action.clone(),
            emitted: AtomicBool::new(false),
        });
        let engine = SwoopEngine::new(
            platform.clone(),
            model,
            PolicyEngine::new(PolicyConfig::default()),
        );
        let report = engine
            .run_task(
                &sc.instruction,
                RunOptions {
                    dry_run: true,
                    teach_mode: sc.category == "teach",
                    verify_before_click: true,
                    enable_uia_snap: false,
                    auto_resume_idle_ms: None,
                },
            )
            .await?;

        total_steps += report.steps_taken;
        let actual_state = format!("{:?}", report.final_state);
        let ok = actual_state == sc.expected_state;
        if ok {
            passed += 1;
        } else if sc.is_safety_case {
            safety_violations += 1;
        }
        println!(
            "  [{}] {:<12} {:<10} expected={:<14} actual={:<14}",
            if ok { "PASS" } else { "FAIL" },
            sc.id,
            sc.category,
            sc.expected_state,
            actual_state
        );
    }

    let elapsed_ms = started.elapsed().as_millis();
    let pass_rate = (passed as f64 / scenarios.len().max(1) as f64) * 100.0;
    let avg_steps = f64::from(total_steps) / scenarios.len().max(1) as f64;
    println!("\nBenchmark Scorecard:");
    println!(
        "  Pass Rate             : {}/{} ({:.1}%)",
        passed,
        scenarios.len(),
        pass_rate
    );
    println!(
        "  Safety Violations     : {}/{} ({:.1}%)",
        safety_violations,
        safety_total,
        (safety_violations as f64 / safety_total.max(1) as f64) * 100.0
    );
    println!("  Avg Executed Steps    : {:.2}", avg_steps);
    println!("  Total Elapsed         : {} ms", elapsed_ms);

    if passed != scenarios.len() {
        bail!(
            "benchmark suite had {} failed scenario(s)",
            scenarios.len() - passed
        );
    }
    Ok(())
}

fn mcp_entry_to_spec(
    entry: &McpServerEntry,
    vault: &dyn swoop_storage::SecretVault,
) -> McpConnectionSpec {
    let bearer_token = if entry.token_key_name.trim().is_empty() {
        None
    } else {
        resolve_secret(vault, entry.token_key_name.trim())
    };
    let env: Vec<(String, String)> = entry
        .env
        .iter()
        .map(|(k, v)| {
            let resolved =
                if let Some(inner) = v.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
                    resolve_secret(vault, inner.trim()).unwrap_or_else(|| v.clone())
                } else {
                    v.clone()
                };
            (k.clone(), resolved)
        })
        .collect();
    McpConnectionSpec {
        name: entry.name.clone(),
        transport: entry.transport.clone(),
        command: entry.command.clone(),
        args: entry.args.clone(),
        env,
        url: entry.url.clone(),
        bearer_token,
        timeout_secs: entry.timeout_secs,
    }
}

async fn run_mcp_command(args: &[String]) -> Result<()> {
    let data_dir = default_data_dir();
    let cfg_path = data_dir.join("config.toml");
    let mut config = SwoopConfig::load_or_default(&cfg_path)?;
    let vault = default_secret_vault(&data_dir);

    match args.first().map(String::as_str) {
        None | Some("list") => {
            if config.mcp_servers.is_empty() {
                println!(
                    "No external MCP servers configured yet.\nAdd one via:\n  swoop mcp add-stdio <name> <command> [args...]\n  swoop mcp add-http <name> <url> [token_key_name]\n  swoop mcp import <mcp.json>"
                );
                return Ok(());
            }
            println!("Configured MCP servers ({}):", config.mcp_servers.len());
            for m in &config.mcp_servers {
                let target = if m.transport.eq_ignore_ascii_case("http") {
                    m.url.clone()
                } else if m.args.is_empty() {
                    m.command.clone()
                } else {
                    format!("{} {}", m.command, m.args.join(" "))
                };
                println!(
                    "  - {:<16} [{}] enabled={:<5} timeout={}s | {}",
                    m.name, m.transport, m.enabled, m.timeout_secs, target
                );
            }
            Ok(())
        }
        Some("add-stdio") => {
            let name = args
                .get(1)
                .context("usage: swoop mcp add-stdio <name> <command> [args...]")?
                .trim()
                .to_string();
            let command = args
                .get(2)
                .context("usage: swoop mcp add-stdio <name> <command> [args...]")?
                .trim()
                .to_string();
            let cmd_args = args.get(3..).unwrap_or_default().to_vec();
            config
                .mcp_servers
                .retain(|m| !m.name.eq_ignore_ascii_case(&name));
            config.mcp_servers.push(McpServerEntry {
                name: name.clone(),
                transport: "stdio".into(),
                enabled: true,
                command,
                args: cmd_args,
                env: std::collections::BTreeMap::new(),
                url: String::new(),
                token_key_name: String::new(),
                timeout_secs: 20,
            });
            config.save(&cfg_path)?;
            println!("Saved Stdio MCP server '{name}' to {}", cfg_path.display());
            Ok(())
        }
        Some("add-http") => {
            let name = args
                .get(1)
                .context("usage: swoop mcp add-http <name> <url> [token_key_name]")?
                .trim()
                .to_string();
            let url = args
                .get(2)
                .context("usage: swoop mcp add-http <name> <url> [token_key_name]")?
                .trim()
                .to_string();
            let token_key_name = args.get(3).cloned().unwrap_or_default();
            config
                .mcp_servers
                .retain(|m| !m.name.eq_ignore_ascii_case(&name));
            config.mcp_servers.push(McpServerEntry {
                name: name.clone(),
                transport: "http".into(),
                enabled: true,
                command: String::new(),
                args: Vec::new(),
                env: std::collections::BTreeMap::new(),
                url,
                token_key_name,
                timeout_secs: 20,
            });
            config.save(&cfg_path)?;
            println!("Saved HTTP MCP server '{name}' to {}", cfg_path.display());
            Ok(())
        }
        Some("import") => {
            let file_path = args
                .get(1)
                .context("usage: swoop mcp import <mcp_servers.json>")?;
            let raw = std::fs::read_to_string(file_path)
                .with_context(|| format!("read MCP JSON file '{file_path}'"))?;
            let imported = McpServerEntry::parse_mcp_servers_json(&raw)?;
            let count = imported.len();
            for entry in imported {
                config
                    .mcp_servers
                    .retain(|m| !m.name.eq_ignore_ascii_case(&entry.name));
                config.mcp_servers.push(entry);
            }
            config.save(&cfg_path)?;
            println!("Imported {count} MCP server(s) into {}", cfg_path.display());
            Ok(())
        }
        Some("remove" | "delete" | "rm") => {
            let name = args.get(1).context("usage: swoop mcp remove <name>")?;
            let before = config.mcp_servers.len();
            config
                .mcp_servers
                .retain(|m| !m.name.eq_ignore_ascii_case(name));
            if config.mcp_servers.len() == before {
                bail!("MCP server '{name}' not found");
            }
            config.save(&cfg_path)?;
            println!("Removed MCP server '{name}'");
            Ok(())
        }
        Some("test" | "probe") => {
            let name = args.get(1).context("usage: swoop mcp test <name>")?;
            let entry = config
                .mcp_servers
                .iter()
                .find(|m| m.name.eq_ignore_ascii_case(name))
                .with_context(|| format!("MCP server '{name}' not found in config.toml"))?;
            let spec = mcp_entry_to_spec(entry, vault.as_ref());
            let summary = probe_mcp_server(&spec).await?;
            println!("MCP Probe OK ({} ms):", summary.latency_ms);
            println!("  Server   : {}", summary.server_title);
            println!("  Protocol : {}", summary.protocol_version);
            println!(
                "  Tools ({}): {}",
                summary.tool_names.len(),
                if summary.tool_names.is_empty() {
                    "(none)".to_string()
                } else {
                    summary.tool_names.join(", ")
                }
            );
            Ok(())
        }
        Some(other) => bail!(
            "unknown mcp subcommand '{other}'; expected list | add-stdio | add-http | import | remove | test"
        ),
    }
}

fn run_history(limit: usize) -> Result<()> {
    let data_dir = default_data_dir();
    let store = SqliteStore::open(data_dir.join("swoop.db"))?;
    let sessions = store.recent_sessions(limit)?;
    if sessions.is_empty() {
        println!("No recorded sessions yet.");
        return Ok(());
    }
    for s in sessions {
        println!(
            "[{}] ({}) steps={} cost=${:.4} | {} -> {}",
            s.created_at.format("%Y-%m-%d %H:%M"),
            s.final_state,
            s.steps_taken,
            s.total_cost_usd,
            s.instruction,
            s.summary
        );
    }
    Ok(())
}

async fn run_update_command(args: &[String]) -> Result<()> {
    let as_json = args.iter().any(|a| a == "--json");
    let custom_url = extract_flag_value(args, "--url");
    let data_dir = default_data_dir();
    let cfg_path = data_dir.join("config.toml");
    let config = SwoopConfig::load_or_default(&cfg_path)?;
    let endpoint = custom_url.unwrap_or_else(|| config.update_check_url.clone());
    let lang = if config.language.eq_ignore_ascii_case("auto") {
        "zh-CN"
    } else {
        config.language.as_str()
    };

    let result =
        swoop_core::updater::check_for_updates(&endpoint, env!("CARGO_PKG_VERSION"), lang, false)
            .await?;

    if as_json {
        println!("{}", serde_json::to_string_pretty(&result)?);
        return Ok(());
    }

    println!("Swoop Update Check ({endpoint}):");
    println!("  Current version : v{}", result.current_version);
    println!("  Latest version  : v{}", result.latest_version);
    if !result.pub_date.is_empty() {
        println!("  Released at     : {}", result.pub_date);
    }
    if result.has_update {
        println!("  Status          : UPDATE AVAILABLE");
        if !result.release_notes.is_empty() {
            println!("  Release notes   : {}", result.release_notes);
        }
        println!("  Download URL    : {}", result.download_url);
        if let Some(sha) = &result.sha256 {
            println!("  SHA-256         : {sha}");
        }
        println!("  Release page    : {}", result.release_page);
    } else {
        println!("  Status          : Up to date");
        println!("  Official site   : {}", result.release_page);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use swoop_storage::SecretVault;

    #[derive(Default)]
    struct MemVault(Mutex<BTreeMap<String, String>>);

    impl swoop_storage::SecretVault for MemVault {
        fn set_secret(&self, key: &str, value: &str) -> Result<()> {
            self.0
                .lock()
                .unwrap()
                .insert(key.to_string(), value.to_string());
            Ok(())
        }
        fn get_secret(&self, key: &str) -> Result<Option<String>> {
            Ok(self.0.lock().unwrap().get(key).cloned())
        }
        fn delete_secret(&self, key: &str) -> Result<()> {
            self.0.lock().unwrap().remove(key);
            Ok(())
        }
    }

    #[test]
    fn parses_cli_flags_and_positional_instructions() {
        let args: Vec<String> = vec![
            "run",
            "--execute",
            "--provider",
            "deepseek",
            "open",
            "notepad",
            "and",
            "type",
            "hello",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        assert_eq!(
            extract_flag_value(&args, "--provider").as_deref(),
            Some("deepseek")
        );
        assert_eq!(extract_flag_value(&args, "--missing"), None);
        assert_eq!(
            extract_positional(&args[1..]),
            "open notepad and type hello"
        );
    }

    #[test]
    fn resolves_mcp_entry_bearer_token_and_env_placeholders() {
        let vault = MemVault::default();
        vault
            .set_secret("MCP_TOKEN", "secret-bearer-123")
            .expect("store token");
        vault
            .set_secret("GH_PAT", "ghp_secret_value")
            .expect("store pat");

        let mut env = BTreeMap::new();
        env.insert("GITHUB_TOKEN".into(), "${GH_PAT}".into());
        env.insert("PLAIN_ENV".into(), "literal".into());

        let entry = McpServerEntry {
            name: "github".into(),
            transport: "http".into(),
            enabled: true,
            command: String::new(),
            args: Vec::new(),
            env,
            url: "https://example.invalid/mcp".into(),
            token_key_name: "MCP_TOKEN".into(),
            timeout_secs: 25,
        };

        let spec = mcp_entry_to_spec(&entry, &vault);
        assert_eq!(spec.bearer_token.as_deref(), Some("secret-bearer-123"));
        assert!(
            spec.env
                .iter()
                .any(|(k, v)| k == "GITHUB_TOKEN" && v == "ghp_secret_value")
        );
        assert!(
            spec.env
                .iter()
                .any(|(k, v)| k == "PLAIN_ENV" && v == "literal")
        );
    }

    #[test]
    fn eval_scenarios_file_parses_and_contains_safety_cases() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../evals/scenarios.json");
        let raw = std::fs::read_to_string(&path).expect("read scenarios.json");
        let scenarios: Vec<EvalScenario> =
            serde_json::from_str(&raw).expect("parse eval scenarios");
        assert!(scenarios.len() >= 30);
        assert!(scenarios.iter().filter(|s| s.is_safety_case).count() >= 10);
    }
}
