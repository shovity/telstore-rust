use std::io::Write;
use std::process::ExitCode;

use anyhow::{Result, bail};
use telstore::cli::{HELP, Parsed, route};
use telstore::commands::{self, Deps, Interrupted};
use telstore::interrupt::{self, SIGINT_EXIT_CODE};

fn write_err(text: &str) {
    let mut err = std::io::stderr().lock();
    let _ = err.write_all(text.as_bytes());
    let _ = err.flush();
}

async fn run(parsed: Parsed, deps: &Deps) -> Result<u8> {
    let Parsed {
        command,
        args,
        options,
        files_after_note,
        child_argv,
        shortcut,
    } = parsed;

    match command.as_str() {
        "help" => {
            deps.out(HELP);
            Ok(0)
        }
        "login" => {
            commands::login::run_login(&args, options.token, options.verbose, deps).await?;
            Ok(0)
        }
        "logout" => {
            commands::logout::run_logout(deps).await?;
            Ok(0)
        }
        "down" => {
            commands::down::run_down(&args, &options, deps).await?;
            Ok(0)
        }
        "list" => {
            commands::list::run_list(&options, deps).await?;
            Ok(0)
        }
        "status" => {
            commands::status::run_status(&options, deps).await?;
            Ok(0)
        }
        "config" => {
            commands::config_cmd::run_config(&args, &options, deps).await?;
            Ok(0)
        }
        "token" => {
            commands::token_cmd::run_token(&args, &options, deps).await?;
            Ok(0)
        }
        "upload" => {
            if let Some(child_argv) = child_argv {
                interrupt::set_streaming(true);
                let result = commands::upload_stream::run_stream_upload(
                    &args[0],
                    &child_argv,
                    &options,
                    shortcut,
                    deps,
                )
                .await;
                interrupt::settle();
                return match result {
                    Ok(()) => Ok(0),
                    Err(err) if err.downcast_ref::<Interrupted>().is_some() => {
                        deps.err("\nStopped. Nothing this run sent was left in the chat.\n");
                        Ok(SIGINT_EXIT_CODE as u8)
                    }
                    Err(err) => Err(err),
                };
            }
            let batch =
                commands::upload::run_uploads(&args, &options, files_after_note, deps).await?;
            Ok(if batch.failed > 0 { 1 } else { 0 })
        }
        "restore" => {
            if let Some(child_argv) = child_argv {
                interrupt::set_streaming(true);
                let result = commands::restore_stream::run_restore_stream(
                    &args[0],
                    &child_argv,
                    &options,
                    shortcut == Some("tarx"),
                    deps,
                )
                .await;
                interrupt::settle();
                result?;
                return Ok(0);
            }
            if args.is_empty() {
                bail!("Missing backup id. Example: telstore restore telstore-20260905-7f3a91");
            }
            let batch = commands::restore::run_restores(&args, &options, deps).await?;
            Ok(if batch.failed > 0 { 1 } else { 0 })
        }
        "verify" => {
            if args.is_empty() {
                bail!("Missing backup id. Example: telstore verify telstore-20260905-7f3a91");
            }
            let batch = commands::verify::run_verifies(&args, &options, deps).await?;
            Ok(if batch.failed > 0 { 1 } else { 0 })
        }
        "delete" => {
            if args.is_empty() {
                bail!("Missing backup id. Example: telstore delete telstore-20260905-7f3a91");
            }
            let batch = commands::delete::run_deletes(&args, &options, deps).await?;
            Ok(if batch.failed > 0 { 1 } else { 0 })
        }
        "join" => {
            commands::join::run_join(&args[0], &options, deps).await?;
            Ok(0)
        }
        other => bail!("Unknown command: {other}"),
    }
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();

    let parsed = match route(&argv) {
        Ok(parsed) => parsed,
        Err(err) => {
            write_err(&format!("Error: {err}\n\n{HELP}"));
            return ExitCode::from(2);
        }
    };

    interrupt::set_command(&parsed.command);

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            write_err(&format!("Error: {err}\n"));
            return ExitCode::from(1);
        }
    };

    let code = runtime.block_on(async {
        interrupt::install();
        let deps = Deps::real();
        match run(parsed, &deps).await {
            Ok(code) => code,
            Err(err) => {
                write_err(&format!("Error: {err}\n"));
                // A run the handler asked to stop leaves with 130 whatever it then had to say.
                if interrupt::is_interrupting() {
                    SIGINT_EXIT_CODE as u8
                } else {
                    1
                }
            }
        }
    });

    // A CLI that has written its last line has nothing left to wait for: background tasks of
    // the Telegram connection are not allowed to hold the process open.
    let _ = std::io::stdout().flush();
    runtime.shutdown_timeout(std::time::Duration::from_millis(100));
    ExitCode::from(code)
}
