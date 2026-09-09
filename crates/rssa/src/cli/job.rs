//! `rssa run …` and `rssa job …`
//!
//! # Why running a job is a top-level verb and asking about one is not
//!
//! Every other noun here is a thing rssa stores; a job is a thing rssa *does*,
//! and `rssa run fold-observations` is how someone thinks about it — reaching
//! for `rssa job run fold-observations` first would be a coincidence. The
//! listing and the history stay under `rssa job` because they are queries about
//! jobs, and a top-level `rssa runs` would sit next to `rssa run` differing by
//! one letter and by everything else.
//!
//! Both spellings are the same two API calls, so nothing behaves differently
//! depending on which one was typed.

use super::format;
use anyhow::Result;
use clap::{Args, Subcommand};
use rssa_client::Client;
use std::collections::BTreeMap;

/// `rssa run <name> [-a k=v]… [--wait]`
#[derive(Debug, Args)]
pub struct RunArgs {
    /// The job to run. `rssa job list` names them.
    pub name: String,

    /// An argument, as `key=value`. Repeat for several.
    ///
    /// The server checks these against what the job declares and refuses an
    /// unknown key rather than ignoring it, so a misspelling is an error here
    /// rather than a run that quietly used the defaults.
    #[arg(short = 'a', long = "arg", value_name = "KEY=VALUE")]
    pub arg: Vec<String>,

    /// Wait for the job and print what it produced.
    ///
    /// Without this the command returns as soon as the daemon has started the
    /// work, which is what a job measured in minutes wants.
    #[arg(long)]
    pub wait: bool,
}

#[derive(Debug, Subcommand)]
pub enum JobCommand {
    /// List the jobs this server can run, and the arguments each takes.
    List,

    /// Show recent invocations of a job.
    Runs {
        /// The job's name.
        name: String,
    },
}

pub async fn run(client: &Client, command: JobCommand, json: bool) -> Result<()> {
    match command {
        JobCommand::List => {
            let jobs = client.jobs().await?;
            if json {
                // The whole record, parameters included: a script that wants to
                // build a `-a` list has nowhere else to read the accepted keys
                // and their patterns from.
                format::print_json(&jobs)?;
            } else {
                format::print_jobs(&jobs);
            }
        }

        JobCommand::Runs { name } => {
            let runs = client.job_runs(&name).await?;
            if json {
                format::print_json(&runs)?;
            } else {
                format::print_job_runs(&name, &runs);
            }
        }
    }

    Ok(())
}

pub async fn run_job(client: &Client, args: RunArgs, json: bool) -> Result<()> {
    let parsed = parse_args(&args.arg)?;
    let result = client.run_job(&args.name, &parsed, args.wait).await?;

    if json {
        // Printed before the failure is raised below, so `--json --wait` on a
        // job that failed still yields the run id and the server's message
        // rather than only an exit code.
        format::print_json(&result)?;
    } else if let Some(outcome) = &result.outcome {
        println!("{}", outcome.summary);
        // The job's own report. Dropping it would leave `--wait` showing one
        // line where the job counted ten things, and `rssa job runs` does not
        // show it either.
        for (key, value) in &outcome.detail {
            println!("  {key}: {}", format::compact_json(value));
        }
    } else if !args.wait {
        println!("started {} as run {}", result.job, result.run);
        println!("check it with `rssa job runs {}`", result.job);
    }

    // A job that failed while we watched must not exit 0 — `rssa run … --wait`
    // is the spelling a script or a cron entry reaches for, and a silent
    // success on a failed fold is how a broken schedule goes unnoticed for a
    // week. The run id goes in the message because the record is written before
    // the job starts, so the failure is inspectable even though it failed.
    if let Some(error) = result.error {
        anyhow::bail!("{} failed (run {}): {error}", result.job, result.run);
    }

    Ok(())
}

/// Turn `-a key=value` into the map the API takes.
///
/// Split on the FIRST `=` only, because a value may contain one — a URL with a
/// query string is the obvious case, and splitting on every `=` would turn
/// `-a url=https://x/?a=b` into a mangled key nobody typed.
///
/// A repeated key is an error rather than a last-one-wins overwrite. `BTreeMap`
/// would silently keep the second, so `-a depth=1 -a depth=2` would run at
/// depth 2 while reading as a mistake in either direction; there is no way to
/// tell which one was meant, and guessing is the version of this that produces
/// a wrong result quietly.
fn parse_args(pairs: &[String]) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();

    for pair in pairs {
        let Some((key, value)) = pair.split_once('=') else {
            anyhow::bail!(
                "`{pair}` is not a key=value pair. Arguments are written as \
                 `-a {pair}=<value>`; `rssa job list` shows what each job accepts."
            );
        };

        let key = key.trim();
        if key.is_empty() {
            anyhow::bail!("`{pair}` has no argument name before the `=`");
        }

        if out.insert(key.to_string(), value.to_string()).is_some() {
            anyhow::bail!("`{key}` was given more than once; pass it once with the value you want");
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_on_the_first_equals_only() {
        let parsed = parse_args(&["url=https://example.com/?a=b".to_string()]).unwrap();
        assert_eq!(parsed["url"], "https://example.com/?a=b");
    }

    #[test]
    fn an_empty_value_is_a_value() {
        // `-a note=` is a caller saying "empty", not a caller making a mistake;
        // refusing it would leave no way to send one.
        let parsed = parse_args(&["note=".to_string()]).unwrap();
        assert_eq!(parsed["note"], "");
    }

    #[test]
    fn a_bare_word_names_itself_in_the_error() {
        let err = parse_args(&["depth".to_string()]).unwrap_err().to_string();
        assert!(err.contains("depth"), "the message must name it: {err}");
    }

    #[test]
    fn a_repeated_key_is_refused() {
        let err = parse_args(&["depth=1".to_string(), "depth=2".to_string()])
            .unwrap_err()
            .to_string();
        assert!(err.contains("depth"), "{err}");
    }
}
