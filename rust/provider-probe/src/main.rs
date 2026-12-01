//! Development-only loopback provider and headless tool-loop probe.
mod completion;
mod core {
    pub(crate) mod tools;
}
mod harness;
mod host;
mod journal;
mod live;
mod provider;
mod sse;
mod stream;
mod websocket;

use serde_json::{Value, json};
use std::{
    ffi::OsString,
    io::{self, Write},
    path::Path,
    process::ExitCode,
};

const PROMPT: &str = "Write the synthetic note, then report completion.";
const LIVE_PROMPT: &str = "For this synthetic acceptance fixture, call write_file exactly once with path workspace/note.txt and content alpha followed by one newline. Wait for the tool result before reporting completion. After it succeeds, respond with exactly: Note written.";
const USAGE: &str = "Usage: vesicle-provider-probe PORT | start PORT NEW_PROJECT | start-etl PORT NEW_PROJECT PROMPT | decide PROJECT CALL_ID allow|deny|confirm|reject | resume PORT PROJECT | start-ws PORT NEW_PROJECT | start-etl-live NEW_PROJECT | resume-live PROJECT (live configuration on stdin)";
fn port(arg: &OsString) -> Result<u16, &'static str> {
    arg.to_str()
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|p| *p != 0)
        .ok_or(USAGE)
}

async fn dispatch(args: &[OsString]) -> Result<Value, &'static str> {
    match args {
        [p] => Ok(json!(host::sample(port(p)?).await?)),
        [cmd, p, dir] if cmd == "start-ws" => host::start_ws(port(p)?, Path::new(dir)).await,
        [cmd, p, dir] if cmd == "start" => {
            host::start(
                provider::Target::Loopback(port(p)?),
                Path::new(dir),
                PROMPT,
                None,
            )
            .await
        }
        [cmd, p, dir, prompt] if cmd == "start-etl" => {
            host::start(
                provider::Target::Loopback(port(p)?),
                Path::new(dir),
                prompt.to_str().ok_or(USAGE)?,
                Some(harness::bundled()?),
            )
            .await
        }
        [cmd, dir, id, decision] if cmd == "decide" => {
            let vote = host::Vote::parse(decision.to_str().ok_or(USAGE)?).ok_or(USAGE)?;
            host::decide(Path::new(dir), id.to_str().ok_or(USAGE)?, vote)
        }
        [cmd, p, dir] if cmd == "resume" => {
            host::resume(provider::Target::Loopback(port(p)?), Path::new(dir)).await
        }
        [cmd, dir] if cmd == "start-etl-live" => {
            host::start(
                provider::Target::Live(live::read()?),
                Path::new(dir),
                LIVE_PROMPT,
                Some(harness::bundled()?),
            )
            .await
        }
        [cmd, dir] if cmd == "resume-live" => {
            host::resume(provider::Target::Live(live::read()?), Path::new(dir)).await
        }
        _ => Err(USAGE),
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match dispatch(&args).await {
        Ok(value) if writeln!(io::stdout().lock(), "{value}").is_ok() => ExitCode::SUCCESS,
        Ok(_) => ExitCode::FAILURE,
        Err(USAGE) => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
        Err(code) => {
            let _ = writeln!(io::stderr().lock(), "{}", json!({"error": code}));
            ExitCode::FAILURE
        }
    }
}
