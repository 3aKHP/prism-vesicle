//! Development-only loopback provider and headless tool-loop probe.
mod completion;
mod core {
    pub(crate) mod tools;
}
mod harness;
mod host;
mod journal;
mod provider;
mod sse;
mod stream;

use serde_json::{Value, json};
use std::{
    ffi::OsString,
    io::{self, Write},
    path::Path,
    process::ExitCode,
};

const PROMPT: &str = "Write the synthetic note, then report completion.";
const USAGE: &str = "Usage: vesicle-provider-probe PORT | start PORT NEW_PROJECT | start-etl PORT NEW_PROJECT PROMPT | decide PROJECT CALL_ID allow|deny|confirm|reject | resume PORT PROJECT";
fn port(arg: &OsString) -> Result<u16, &'static str> {
    arg.to_str()
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|p| *p != 0)
        .ok_or(USAGE)
}

async fn dispatch(args: &[OsString]) -> Result<Value, &'static str> {
    match args {
        [p] => {
            let reply = provider::first(port(p)?).await?;
            if reply
                .tool_calls
                .iter()
                .any(|call| call.name != "write_file")
            {
                return Err("probe.invalid_call");
            }
            Ok(json!(reply))
        }
        [cmd, p, dir] if cmd == "start" => {
            host::start(port(p)?, Path::new(dir), PROMPT, None).await
        }
        [cmd, p, dir, prompt] if cmd == "start-etl" => {
            host::start(
                port(p)?,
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
        [cmd, p, dir] if cmd == "resume" => host::resume(port(p)?, Path::new(dir)).await,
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
