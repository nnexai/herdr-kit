pub mod adapter;
pub mod artifacts;
#[cfg(test)]
mod blocked_tests;
pub mod brief;
pub mod caller;
pub mod cli;
pub mod config;
pub mod conversation;
pub mod error;
pub mod exec;
pub mod ext;
pub mod fold;
pub mod git;
pub mod host;
pub mod ids;
pub mod ingest;
pub mod journal;
pub mod kinds;
pub mod launch;
pub mod lifecycle;
pub mod paths;
pub mod place;
pub mod reconcile;
pub mod release;
pub mod remote;
pub mod remote_place;
pub mod remote_worker;
#[cfg(test)]
mod remote_tests;
pub mod role;
pub mod rules;
pub mod state;
pub mod stats;
pub mod views;
pub mod watch;

use anyhow::Result;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub struct Ctx {
    pub root: PathBuf,
    pub paths: paths::CoordPaths,
    pub hc: Box<dyn adapter::Hc>,
    pub app: Box<dyn adapter::App>,
    pub clock: Box<dyn Fn() -> u64>,
    pub op: String,
    pub cause: Option<u64>,
    /// Directories searched for role programs: the process `PATH`.
    pub path: Vec<PathBuf>,
}

impl Ctx {
    pub fn new(root: &Path) -> Result<Ctx> {
        let root = if root.is_absolute() {
            root.to_path_buf()
        } else {
            std::env::current_dir()?.join(root)
        };
        Ok(Ctx {
            paths: paths::CoordPaths::new(&root),
            root,
            hc: Box::new(adapter::ProcHc::from_env()),
            app: Box::new(adapter::ProcApp::from_env()),
            op: new_op()?,
            cause: None,
            path: kit_core::paths::path_dirs(),
            clock: Box::new(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis()
                    .try_into()
                    .unwrap_or(u64::MAX)
            }),
        })
    }

    pub fn now(&self) -> u64 {
        (self.clock)()
    }

    pub fn journal(&self) -> Result<journal::Journal> {
        journal::Journal::with_context(&self.paths, self.op.clone(), self.cause)
    }

    pub fn cli(&self) -> String {
        shell_join(&self.cli_argv())
    }

    pub fn cli_argv(&self) -> Vec<String> {
        let stable = self.root.join("bin/kit-coord");
        let binary = if stable.is_file() {
            stable
        } else {
            std::env::current_exe().unwrap_or(stable)
        };
        let mut argv = vec![binary.to_string_lossy().into_owned()];
        if kit_core::paths::data_dir().ok().as_deref() != Some(self.root.as_path()) {
            argv.extend([
                "--data-dir".to_owned(),
                self.root.to_string_lossy().into_owned(),
            ]);
        }
        argv
    }

    pub fn config(&self) -> Result<config::Config> {
        Ok(config::Config::load(&self.paths)?.unwrap_or_default())
    }

    /// The role guidance the coordinator is given on this machine.
    pub fn role_guidance(&self) -> Result<String> {
        Ok(role::guidance(
            &self.paths,
            &self.path,
            &self.config()?.coordinator_role,
            kit_core::usage::resolve::default_omp_config_path().as_deref(),
        ))
    }
}

pub fn new_op() -> Result<String> {
    let bytes = ids::random::<5>()?;
    let bits = bytes.into_iter().fold(0u64, |n, b| (n << 8) | u64::from(b));
    let alphabet = b"abcdefghijklmnopqrstuvwxyz234567";
    Ok((0..8)
        .rev()
        .map(|i| alphabet[((bits >> (i * 5)) & 31) as usize] as char)
        .collect())
}

/// Test `PATH`: a `stub-bin` directory under `root` holding stub executables
/// for every known harness and the `runner` and `fake` test programs.
#[cfg(test)]
pub fn stub_path(root: &Path) -> Vec<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let bin = root.join("stub-bin");
    std::fs::create_dir_all(&bin).unwrap();
    for name in role::KNOWN_HARNESSES.iter().chain(&["runner", "fake"]) {
        let program = bin.join(name);
        std::fs::write(&program, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    vec![bin]
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_+-./:=@".contains(&c))
    {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}
/// `argv` as one shell command line.
pub fn shell_join(argv: &[String]) -> String {
    argv.iter()
        .map(|s| shell_quote(s))
        .collect::<Vec<_>>()
        .join(" ")
}

pub enum Output {
    Json(serde_json::Value),
    Text(String),
    /// A JSON reply on standard output that ends the process with this code.
    Exit(serde_json::Value, i32),
}

pub async fn run(root: &Path, args: cli::CoordArgs) -> Result<Output> {
    use caller::Caller;
    use cli::{
        ArtifactsCommand, ConfigCommand, CoordCommand as C, InboxCommand, RolesCommand,
        TaskCommand, WsCommand,
    };
    use ids::{TaskId, WsId};
    use serde_json::json;
    use std::io::Read;

    let mut ctx = Ctx::new(root)?;
    ctx.cause = args.cause;
    let cmd = args.command;
    if let C::Remote(cli::RemoteArgs {
        verb: cli::RemoteVerb::Serve,
    }) = &cmd
    {
        // A host verb answers with exactly one JSON object on stdout.
        let terminal = std::env::var("HC_TERMINAL_ID")
            .ok()
            .filter(|s| !s.is_empty());
        let limit = (remote::MAX_HEADER + remote::MAX_BODY + 2) as u64;
        let mut input = Vec::new();
        std::io::stdin().take(limit).read_to_end(&mut input)?;
        let answer = host::serve(&ctx, terminal.as_deref(), &input);
        return Ok(Output::Exit(answer.reply, answer.exit));
    }
    let read_only = matches!(
        &cmd,
        C::Status { .. }
            | C::Conversation { .. }
            | C::Board { .. }
            | C::Log { .. }
            | C::Explain { .. }
            | C::Roles { command: None, .. }
            | C::Ws {
                command: WsCommand::List { .. }
            }
            | C::Inbox { command: None, .. }
            | C::Stats { .. }
            | C::Artifacts {
                command: ArtifactsCommand::List { .. }
                    | ArtifactsCommand::Read { .. }
                    | ArtifactsCommand::Preview { .. },
            }
    );
    let caller = if read_only {
        Caller::Person { terminal: None }
    } else {
        caller::resolve(&ctx)?
    };
    if matches!(caller, Caller::RemoteDelegate { .. }) {
        // A remote delegate files into its host outbox and can do nothing else.
        return Ok(Output::Json(match cmd {
            C::Report {
                outcome,
                summary,
                result,
                attach,
                attach_ref,
            } => host::file(
                &ctx,
                &caller,
                host::Filing::Report {
                    outcome,
                    summary: &summary,
                    result: result.as_deref(),
                    attach: &attach,
                    attach_ref: &attach_ref,
                },
            )?,
            C::Note { text } => host::file(&ctx, &caller, host::Filing::Note(&text))?,
            _ => {
                return Err(error::refused(
                    "forbidden_caller",
                    "a remote delegate can only report and note",
                ));
            }
        }));
    }
    let person = matches!(caller, Caller::Person { .. });
    let coordinator = matches!(caller, Caller::Coordinator);
    let delegate = matches!(caller, Caller::Delegate { .. });
    let watcher = matches!(caller, Caller::Watcher);
    let allowed = if read_only {
        true
    } else {
        match &cmd {
            C::Up { .. }
            | C::Down
            | C::Restart { .. }
            | C::Rate { .. }
            | C::Config { .. }
            | C::Say { .. }
            | C::Machines { .. }
            | C::Remote(_)
            | C::Artifacts {
                command:
                    ArtifactsCommand::Open { .. }
                    | ArtifactsCommand::Reveal { .. }
                    | ArtifactsCommand::Delete { .. }
                    | ArtifactsCommand::Prune { .. },
            } => person,
            C::Handoff { .. } => coordinator,
            C::ReconcileResult { .. } => coordinator,
            C::Report { .. } | C::Note { .. } => delegate,
            C::Watch => person || watcher,
            _ => person || coordinator,
        }
    };
    if !allowed {
        let code = if matches!(cmd, C::Report { .. } | C::Note { .. }) {
            "not_a_delegate"
        } else {
            "forbidden_caller"
        };
        return Err(error::refused(
            code,
            "caller is not permitted to run this command",
        ));
    }
    let value = match cmd {
        C::Up { if_enabled } => lifecycle::up(&ctx, if_enabled)?,
        C::Down => lifecycle::down(&ctx)?,
        C::Status { .. } => lifecycle::status(&ctx)?,
        C::Say { text, question } => conversation::say(&ctx, &caller, &text, question.as_deref())?,
        C::Conversation { limit, .. } => conversation::conversation(&ctx, usize::from(limit))?,
        C::Restart { force } => lifecycle::restart(&ctx, &caller, force)?,
        C::Handoff { note } => lifecycle::handoff(&ctx, &caller, note.as_deref())?,
        C::Watch => watch::run(ctx).await?,
        C::Ws { command } => match command {
            WsCommand::Open(a) => place::ws_open(&ctx, &caller, &a)?,
            WsCommand::Close {
                ws,
                summary,
                outcome,
            } => place::ws_close(&ctx, &caller, &WsId::parse(&ws)?, &summary, outcome.into())?,
            WsCommand::List { all } => place::ws_list(&ctx, all)?,
        },
        C::Task { command } => match command {
            TaskCommand::Start(a) => place::task_start(&ctx, &caller, &a)?,
            TaskCommand::Send { task, text, file } => {
                let text = if let Some(text) = text {
                    text
                } else {
                    let path = file.expect("clap requires a file or text");
                    let mut text = String::new();
                    if path == Path::new("-") {
                        std::io::stdin().take(1_048_577).read_to_string(&mut text)?;
                    } else {
                        std::fs::File::open(path)?
                            .take(1_048_577)
                            .read_to_string(&mut text)?;
                    }
                    anyhow::ensure!(text.len() <= 1_048_576, "message exceeds 1 MiB");
                    text
                };
                place::task_send(&ctx, &caller, &TaskId::parse(&task)?, &text)?
            }
            TaskCommand::Close {
                task,
                reason,
                outcome,
                discard_unread,
            } => place::task_close(
                &ctx,
                &caller,
                &TaskId::parse(&task)?,
                &reason,
                outcome.map(Into::into),
                discard_unread,
            )?,
        },
        C::Report {
            outcome,
            summary,
            result,
            attach,
            attach_ref,
        } => place::report(
            &ctx,
            &caller,
            outcome,
            &summary,
            result.as_deref(),
            &attach,
            &attach_ref,
        )?,
        C::Artifacts { command } => match command {
            ArtifactsCommand::List { ws, task, .. } => {
                artifacts::list(&ctx, ws.as_deref(), task.as_deref())?
            }
            ArtifactsCommand::Read { id, max_bytes, .. } => {
                artifacts::read_text(&ctx, &id, max_bytes)?
            }
            ArtifactsCommand::Preview {
                id, inline_bytes, ..
            } => artifacts::preview_image(&ctx, &id, inline_bytes)?,
            ArtifactsCommand::Open { id, allow_html } => {
                artifacts::open_external(&ctx, &id, allow_html)?
            }
            ArtifactsCommand::Reveal { id } => artifacts::reveal_external(&ctx, &id)?,
            ArtifactsCommand::Delete { target } => artifacts::delete(&ctx, &caller, &target)?,
            ArtifactsCommand::Prune {
                older_than,
                dry_run,
            } => artifacts::prune(&ctx, &caller, &older_than, dry_run)?,
        },
        C::Note { text } => place::note(&ctx, &caller, &text)?,
        C::Release { ws } => {
            let outcome = release::release_ws(
                &ctx,
                &ctx.journal()?,
                &caller.actor(),
                &WsId::parse(&ws)?,
                release::Mode::Command,
            )?;
            json!({"ws":ws,"cleaned":outcome.cleaned,"released":outcome.released,"retained":outcome.retained})
        }
        C::ReconcileResult {
            task,
            source_task,
            result,
        } => release::reconcile_result(
            &ctx,
            &ctx.journal()?,
            &caller.actor(),
            &TaskId::parse(&task)?,
            &TaskId::parse(&source_task)?,
            &result,
        )?,
        C::Decide(a) => place::decide(&ctx, &caller, &a)?,
        C::Ask(a) => place::ask(&ctx, &caller, &a)?,
        C::Instruct(a) => place::instruct(&ctx, &caller, &a)?,
        C::Thread { command } => place::thread(&ctx, &caller, &command)?,
        C::Correct(a) => place::correct(&ctx, &caller, &a)?,
        C::Scout(a) => place::scout(&ctx, &caller, &a)?,
        C::Inbox {
            command: Some(InboxCommand::Ack { seq }),
            ..
        } => place::inbox_ack(&ctx, &caller, seq)?,
        C::Inbox { command: None, .. } => {
            let j = ctx.journal()?;
            views::inbox(&j, &j.read_state()?)?
        }
        C::Board { json, all } => {
            let state = ctx.journal()?.read_state()?;
            return Ok(if json {
                Output::Json(views::board(&state, None, ctx.now(), all))
            } else {
                let mut text = views::board_text(&state, ctx.now(), all);
                text.push_str(&ext::section(&ctx.paths, false));
                Output::Text(text)
            });
        }
        C::Log {
            json,
            limit,
            before_seq,
            after_seq,
            since,
            ws,
            task,
        } => {
            let (after_seq, since_ms) = match since {
                Some(s) => match s.parse::<u64>() {
                    Ok(seq) => (Some(after_seq.map_or(seq, |n| n.max(seq))), None),
                    Err(_) => (after_seq, Some(stats::parse_since(&s, ctx.now())?)),
                },
                None => (after_seq, None),
            };
            let q = journal::LogQuery {
                limit: usize::from(limit),
                before_seq,
                after_seq,
                since_ms,
                ws: ws.as_deref().map(WsId::parse).transpose()?,
                task: task.as_deref().map(TaskId::parse).transpose()?,
            };
            let j = ctx.journal()?;
            return Ok(if json {
                Output::Json(views::log(&j, &q, ctx.now())?)
            } else {
                Output::Text(views::log_text(&j.page(&q)?))
            });
        }
        C::Explain { id, json } => {
            let j = ctx.journal()?;
            let value = views::explain(&j, &j.read_state()?, &id, ctx.now())?;
            return Ok(if json {
                Output::Json(value)
            } else {
                Output::Text(views::explain_text(&value))
            });
        }
        C::Ext { name } => match name {
            Some(name) => ext::query(&ctx.paths, &name)?,
            None => ext::list(&ctx.paths)?,
        },
        C::Roles { guidance: true, .. } => return Ok(Output::Text(ctx.role_guidance()?)),
        C::Roles {
            defaults,
            name,
            command,
            ..
        } => match command {
            Some(RolesCommand::Create(args)) => {
                let created = role::create(&ctx.paths, &args)?;
                json!({"action": "created", "role": role::to_json(&created, &ctx.path)})
            }
            Some(RolesCommand::Edit(args)) => {
                let updated = role::edit(&ctx.paths, &args)?;
                json!({"action": "updated", "role": role::to_json(&updated, &ctx.path)})
            }
            Some(RolesCommand::Delete { name }) => {
                role::delete(&ctx.paths, &name)?;
                json!({"action": "deleted", "name": name})
            }
            Some(RolesCommand::Reset { name }) => {
                let restored = role::reset(&ctx.paths, &name)?;
                json!({"action": "reset", "role": role::to_json(&restored, &ctx.path)})
            }
            None => {
                let usage_snap = (!defaults)
                    .then(|| kit_core::usage::read_cached(&ctx.root.join("usage"), ctx.now()));
                let omp_cfg = (!defaults)
                    .then(kit_core::usage::resolve::default_omp_config_path)
                    .flatten();
                if let Some(name) = name {
                    let r = if defaults {
                        let text = role::builtin(&name).ok_or_else(|| {
                            error::refused("role_not_found", format!("unknown role: {name}"))
                        })?;
                        role::parse(&name, text, role::RoleSource::Builtin)?
                    } else {
                        role::load_or_not_found(&ctx.paths, &name)?
                    };
                    role::to_json_with_usage(
                        &r,
                        &ctx.path,
                        usage_snap.as_ref(),
                        omp_cfg.as_deref(),
                        ctx.now(),
                    )
                } else {
                    let roles = if defaults {
                        role::BUILTIN
                            .iter()
                            .map(|(name, _)| ((*name).to_owned(), role::RoleSource::Builtin, false))
                            .collect()
                    } else {
                        role::list(&ctx.paths)?
                    };
                    let mut out = Vec::new();
                    for (name, _source, _overrides) in roles {
                        let r = if defaults {
                            role::parse(
                                &name,
                                role::builtin(&name).unwrap(),
                                role::RoleSource::Builtin,
                            )?
                        } else {
                            role::load(&ctx.paths, &name)?
                        };
                        out.push(role::to_json_with_usage(
                            &r,
                            &ctx.path,
                            usage_snap.as_ref(),
                            omp_cfg.as_deref(),
                            ctx.now(),
                        ));
                    }
                    json!({"roles": out})
                }
            }
        },
        C::Rate {
            target,
            value,
            note,
        } => place::rate(&ctx, &caller, &target, value.into(), note.as_deref())?,
        C::Config {
            command: ConfigCommand::Set { key, value },
        } => place::config_set(&ctx, &caller, &key, &value)?,
        C::Stats { since, .. } => place::stats(&ctx, since.as_deref())?,
        C::Remote(args) => match args.verb {
            cli::RemoteVerb::Pair { origin, key_file } => host::pair(&ctx, &origin, &key_file)?,
            cli::RemoteVerb::Unpair { origin } => host::unpair(&ctx, &origin)?,
            cli::RemoteVerb::Serve => unreachable!("served before caller resolution"),
        },
        C::Machines { command } => match command {
            cli::MachinesCommand::Keygen { file } => remote::keygen(&file)?,
            cli::MachinesCommand::Enroll {
                name,
                host_cli,
                host_data_dir,
                key_file,
            } => remote::enroll(&ctx, &name, &host_cli, &host_data_dir, &key_file)?,
            cli::MachinesCommand::Unenroll { name, local_only } => {
                remote::unenroll(&ctx, &caller.actor(), &name, local_only)?
            }
        },
    };
    Ok(Output::Json(value))
}
