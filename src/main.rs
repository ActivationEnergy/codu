use clap::Parser;
use codu::cli::Cli;
use codu::fs_util::canonical_directory;
use codu::models::{
    ProviderKind, QuickFilter, Session, SortKey, annotate_current_dir, filter_and_sort_sessions,
};
use codu::output::{StartupProgress, write_json, write_tsv};
use codu::providers::{
    AgyProvider, ClaudeProvider, CodexProvider, DshProvider, Provider, deduplicate_sources,
};
use codu::tui::run_tui;
use std::cmp::Reverse;
use std::io::{self, IsTerminal};
use std::process::ExitCode;

fn build_providers(sources: &[ProviderKind]) -> Vec<Box<dyn Provider>> {
    deduplicate_sources(sources)
        .into_iter()
        .map(|kind| -> Box<dyn Provider> {
            match kind {
                ProviderKind::Codex => Box::new(CodexProvider::from_env()),
                ProviderKind::Agy => Box::new(AgyProvider::from_env()),
                ProviderKind::Dsh => Box::new(DshProvider::from_env()),
                ProviderKind::Claude => Box::new(ClaudeProvider::from_env()),
            }
        })
        .collect()
}

fn run() -> io::Result<()> {
    let cli = Cli::parse();
    let launch_cwd = std::env::current_dir()
        .ok()
        .map(|p| canonical_directory(&p));
    let providers = build_providers(&cli.source);

    let interactive =
        !cli.json && !cli.plain && io::stdin().is_terminal() && io::stdout().is_terminal();
    let progress = StartupProgress::new(interactive && io::stderr().is_terminal());
    progress.update("正在并行扫描本地会话...");

    let directory = cli.directory.as_deref();
    let results =
        codu::providers::discover_sources(&providers, None, directory, &|msg| progress.update(msg));
    drop(progress);

    let mut sessions: Vec<Session> = Vec::new();
    let mut dsh_note = None;
    for (kind, res) in results {
        if kind == ProviderKind::Dsh {
            dsh_note = res.fallback_note.clone();
        }
        if (cli.verbose || (kind == ProviderKind::Dsh && !interactive))
            && let Some(note) = res.fallback_note
        {
            eprintln!("[{}] {note}", kind.label());
        }
        sessions.extend(res.sessions);
    }

    annotate_current_dir(&mut sessions, launch_cwd.as_deref());
    sessions.sort_by_key(|s| Reverse(s.updated));

    if cli.json || cli.plain || !interactive {
        let filtered = filter_and_sort_sessions(
            &sessions,
            None,
            QuickFilter::All,
            cli.query.as_deref().unwrap_or(""),
            SortKey::Smart,
            true,
            cli.allow_local_delete,
        );
        let mut out = io::stdout().lock();
        if cli.json {
            write_json(&mut out, &filtered, cli.allow_local_delete)?;
        } else {
            write_tsv(&mut out, &filtered, cli.allow_local_delete)?;
        }
    } else {
        run_tui(
            providers,
            sessions,
            cli.allow_local_delete,
            cli.directory.clone(),
            launch_cwd,
            cli.query.unwrap_or_default(),
            dsh_note,
        )?;
    }

    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("codu: {err}");
            ExitCode::FAILURE
        }
    }
}
