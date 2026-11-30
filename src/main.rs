use std::io::{BufRead, IsTerminal, Write};
use std::process::ExitCode;

use clap::Parser;

use copilot_sdk::types::SessionId;
use picopilot::config::AppConfig;
use picopilot::headless;
use picopilot::provider_config;
use picopilot::runtime::{connect, connect_with_toolset};
use picopilot::settings;
use picopilot::startup::{resolve_startup, StartupOutcome};
use picopilot::toolset::Toolset;
use picopilot::tui;
use picopilot::wizard::run_setup_wizard;

#[tokio::main]
async fn main() -> ExitCode {
    let config = AppConfig::parse();

    match run(config).await {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("picopilot: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run(config: AppConfig) -> Result<bool, Box<dyn std::error::Error>> {
    let print_prompt = if config.print {
        let prompt = headless::read_prompt(config.prompt.as_deref())?;
        if prompt.is_empty() {
            return Err("Input must be provided either through stdin or as a prompt argument when using --print".into());
        }
        Some(prompt)
    } else {
        None
    };
    let Some(config_path) = provider_config::config_file_path() else {
        return Err("could not determine a home directory for the provider config file".into());
    };

    let outcome = resolve_startup(&config_path, config.configure, |existing| {
        run_setup_wizard(&config, &config_path, existing)
    })
    .await?;
    let provider_config = match outcome {
        StartupOutcome::ExitAfterConfigure => return Ok(true),
        StartupOutcome::Continue(provider_config) => provider_config,
    };

    // Claude settings: `env` reaches the runtime and its tools; `model` is a default for --model.
    let mut config = config;
    let home = settings::home_dir();
    let claude_settings = settings::load(&config.working_directory()?, home.as_deref());
    for (key, value) in settings::env(&claude_settings) {
        std::env::set_var(key, value);
    }
    if config.model.is_none() {
        config.model = settings::model(&claude_settings);
    }
    config.minimal_prompt |= provider_config.prompt.minimal_prompt;
    config.agents_md |= provider_config.prompt.agents_md;
    config.skills |= provider_config.prompt.skills;
    let reduced_motion = config.reduced_motion;
    let toolset = config
        .tools
        .as_deref()
        .map(Toolset::parse_cli)
        .transpose()?;
    let mut runtime = match toolset {
        Some(toolset) => {
            connect_with_toolset(&config, &provider_config, &config_path, toolset).await?
        }
        None => connect(&config, &provider_config, &config_path).await?,
    };
    let resume = match (&config.resume, config.continue_session) {
        (Some(id), _) => Some(SessionId::new(id.clone())),
        (None, true) => Some(
            runtime
                .latest_session_id()
                .await?
                .ok_or("No conversation found to continue")?,
        ),
        (None, false) => None,
    };
    if config.starts_in_plan_mode() && resume.is_none() {
        runtime.set_plan_mode(true).await?;
    }
    if let Some(prompt) = print_prompt {
        if let Some(id) = resume {
            Box::pin(runtime.resume(id)).await?;
            if let Some(toolset) = toolset {
                Box::pin(runtime.set_toolset(toolset)).await?;
            }
            if config.starts_in_plan_mode() {
                runtime.set_plan_mode(true).await?;
            }
        }
        return Ok(headless::run(runtime, prompt, config.output_format).await);
    }
    // Like Claude, interactive sessions in an untrusted folder ask first (`-p` does not).
    if std::io::stdin().is_terminal() && !runtime.folder_trusted().await {
        if !ask_folder_trust(&runtime.working_directory)? {
            return Ok(true);
        }
        runtime.trust_folder().await?;
    }
    let mut startup = Vec::new();
    let resumed = resume.is_some();
    startup.extend(resume.map(tui::UiAction::Resume));
    if config.starts_in_plan_mode() {
        if resumed {
            startup.push(tui::UiAction::SetPlanMode(true));
        } else {
            startup.push(tui::UiAction::PlanModeChanged(true));
        }
    }
    startup.extend(config.prompt.clone().map(tui::UiAction::Send));
    tui::run_with_startup(runtime, reduced_motion, startup).await?;
    Ok(true)
}

fn ask_folder_trust(directory: &std::path::Path) -> std::io::Result<bool> {
    let mut out = std::io::stdout();
    write!(
        out,
        "Do you trust the files in this folder?\n\n  {}\n\npicopilot may read, edit, and \
         execute files here.\nTrust this folder? [y/N] ",
        directory.display()
    )?;
    out.flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes" | "Yes"))
}
