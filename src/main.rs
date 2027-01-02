use std::{
    env, fs,
    io::{self, Write},
    path::Path,
    process::ExitCode,
    time::SystemTime,
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, SecondsFormat, Utc};
use pi_routines::{
    control::{self, Offline, Request},
    definition::validate_file,
    render::preview_file,
};

const USAGE: &str = "usage: pi-routines COMMAND
  daemon | list | status | launch-agent LABEL
  maintenance pause [--offline] | inspect | resume | cleanup [--apply]
  maintenance backup FILE | restore FILE
  validate PATH | render FILE [--at TIME]
  deploy SOURCE PATH | run SOURCE:NAME [--at TIME]
  history [SOURCE:NAME] | logs ID | open ID | cancel ID
  resolve ID [--confirm-absent]";

fn main() -> ExitCode {
    match run(SystemTime::now().into()) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("{error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(invoked_at: DateTime<Utc>) -> Result<bool> {
    let mut args = env::args_os().skip(1);
    let command = args.next();
    let args: Vec<_> = args.collect();
    let command = command
        .as_deref()
        .map(|value| value.to_str().context(USAGE))
        .transpose()?;
    let request = match (command, args.as_slice()) {
        #[cfg(target_os = "macos")]
        (Some(pi_routines::interactive::wrapper::MODE), [reference]) => {
            let reference = reference.to_str().context("invalid wrapper reference")?;
            pi_routines::interactive::wrapper::run(reference)
                .map_err(|_| anyhow::anyhow!("Desktop wrapper denied or failed"))?;
            return Ok(true);
        }
        (None | Some("--help" | "-h" | "help"), []) => {
            println!("{USAGE}");
            return Ok(true);
        }
        (Some("daemon"), []) => {
            #[cfg(target_os = "macos")]
            {
                control::run_native(&control::state_dir()?)?;
                return Ok(true);
            }
            #[cfg(not(target_os = "macos"))]
            bail!("daemon requires macOS and an owner-verified runner configuration");
        }
        (Some("launch-agent"), [label]) => {
            print!(
                "{}",
                control::launch_agent(&control::state_dir()?, &utf8(label)?)?
            );
            return Ok(true);
        }
        (Some("maintenance"), [action, rest @ ..]) => match (action.to_str().context(USAGE)?, rest)
        {
            ("pause", []) => Request::Pause {},
            (action, rest) => {
                let operation = match (action, rest) {
                    ("pause", [flag]) if flag == "--offline" => Offline::Pause,
                    ("inspect", []) => Offline::Inspect,
                    ("resume", []) => Offline::Resume,
                    ("cleanup", []) => Offline::Cleanup { apply: false },
                    ("cleanup", [flag]) if flag == "--apply" => Offline::Cleanup { apply: true },
                    ("backup", [file]) => Offline::Backup(Path::new(file)),
                    ("restore", [file]) => Offline::Restore(Path::new(file)),
                    _ => bail!("{USAGE}"),
                };
                println!(
                    "{}",
                    control::offline(&control::state_dir()?, operation, invoked_at)?.trim_end()
                );
                return Ok(true);
            }
        },
        (Some("validate"), [path]) => {
            validate(Path::new(path))?;
            return Ok(true);
        }
        (Some("render"), [file, rest @ ..]) => {
            let at = at_option(rest)?;
            let path = Path::new(file);
            let rendered = preview_file(path, invoked_at, at.as_deref())?;
            eprintln!("Preview of local file: {:?}", path);
            io::stdout().lock().write_all(rendered.prompt.as_bytes())?;
            return Ok(true);
        }
        (Some("list"), []) => Request::List {},
        (Some("status"), []) => Request::Status {},
        (Some("history"), []) => Request::History { routine: None },
        (Some("history"), [id]) => Request::History {
            routine: Some(utf8(id)?),
        },
        (Some("deploy"), [alias, path]) => Request::Deploy {
            alias: utf8(alias)?,
            checkout: std::path::absolute(path)?,
        },
        (Some("run"), [id, rest @ ..]) => Request::Run {
            routine: utf8(id)?,
            at: Some(
                at_option(rest)?
                    .unwrap_or_else(|| invoked_at.to_rfc3339_opts(SecondsFormat::AutoSi, true)),
            ),
        },
        (Some("logs"), [id]) => Request::Logs {
            execution: execution(id)?,
        },
        (Some("open"), [id]) => Request::Open {
            execution: execution(id)?,
        },
        (Some("cancel"), [id]) => Request::Cancel {
            execution: execution(id)?,
        },
        (Some("resolve"), [id, rest @ ..]) => {
            ensure!(
                rest.is_empty() || matches!(rest, [flag] if flag == "--confirm-absent"),
                "{USAGE}"
            );
            Request::Resolve {
                execution: execution(id)?,
                confirm_absent: !rest.is_empty(),
            }
        }
        _ => bail!("{USAGE}"),
    };
    let reply = control::request(&control::state_dir()?, &request)?;
    let text = reply.text.trim_end();
    if reply.ok {
        println!("{text}");
    } else {
        eprintln!("{text}");
    }
    Ok(reply.ok)
}

fn utf8(value: &std::ffi::OsStr) -> Result<String> {
    Ok(value.to_str().context("expected a UTF-8 argument")?.into())
}

fn at_option(rest: &[std::ffi::OsString]) -> Result<Option<String>> {
    match rest {
        [] => Ok(None),
        [flag, time] if flag == "--at" => Ok(Some(utf8(time)?)),
        _ => bail!("{USAGE}"),
    }
}

fn execution(id: &std::ffi::OsStr) -> Result<i64> {
    let id: i64 = utf8(id)?
        .parse()
        .context("expected a positive execution ID")?;
    ensure!(id > 0, "expected a positive execution ID");
    Ok(id)
}

fn validate(path: &Path) -> Result<()> {
    if !fs::symlink_metadata(path)
        .with_context(|| format!("inspect {path:?}"))?
        .is_dir()
    {
        validate_file(path)?;
        println!("Validated {path:?}");
        return Ok(());
    }
    let directory = path.join("routines");
    ensure!(
        fs::symlink_metadata(&directory)
            .with_context(|| format!("inspect {directory:?}"))?
            .is_dir(),
        "expected a routines/ directory, not a symlink"
    );
    let mut files = fs::read_dir(&directory)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<Vec<_>>>()?;
    files.retain(|file| file.extension().is_some_and(|ext| ext == "md"));
    files.sort();
    let mut invalid = 0;
    for file in &files {
        if let Err(error) = validate_file(file) {
            eprintln!("{error:#}");
            invalid += 1;
        }
    }
    ensure!(invalid == 0, "{invalid} invalid routine file(s)");
    println!("Validated {} routine file(s) in {directory:?}", files.len());
    Ok(())
}
