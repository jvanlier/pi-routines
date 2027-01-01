use std::{
    env,
    io::{self, Write},
    path::Path,
    process::ExitCode,
    time::SystemTime,
};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use pi_routines::render::preview_file;

fn main() -> ExitCode {
    let invoked_at = SystemTime::now().into();
    match run(invoked_at) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(invoked_at: DateTime<Utc>) -> Result<()> {
    const USAGE: &str = "usage: pi-routines render FILE [--at TIME]";
    let mut args = env::args_os().skip(1);
    let Some(command) = args.next() else {
        return Ok(());
    };
    #[cfg(target_os = "macos")]
    if command == pi_routines::interactive::wrapper::MODE {
        let reference = args.next().context("missing wrapper reference")?;
        ensure!(args.next().is_none(), "unexpected wrapper arguments");
        let reference = reference.to_str().context("invalid wrapper reference")?;
        return pi_routines::interactive::wrapper::run(reference)
            .map_err(|_| anyhow::anyhow!("Desktop wrapper denied or failed"));
    }
    ensure!(command == "render", "{USAGE}");
    let file = args.next().context(USAGE)?;
    let at = if let Some(flag) = args.next() {
        ensure!(flag == "--at", "{USAGE}");
        Some(
            args.next()
                .context(USAGE)?
                .into_string()
                .ok()
                .context("--at: expected UTF-8 time")?,
        )
    } else {
        None
    };
    ensure!(args.next().is_none(), "{USAGE}");
    let path = Path::new(&file);
    let rendered = preview_file(path, invoked_at, at.as_deref())?;
    eprintln!("Preview of local file: {}", path.display());
    io::stdout().lock().write_all(rendered.prompt.as_bytes())?;
    Ok(())
}
