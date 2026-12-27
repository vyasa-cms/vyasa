//! `ai-eval`: compare the two agent harnesses on a Theme Studio brief set.
//! See `vyasa_ai_eval::cli::USAGE`. `ai-eval replay DIR` replays the task
//! briefs in `DIR` from their cassettes, offline. `ai-eval freshness FILE` runs
//! the site's freshness rules over a Sarathi freshness set, offline. `ai-eval
//! import FILE` scores an import set with no model: the baseline.

use std::process::ExitCode;

use vyasa_ai_eval::cli::{execute, parse, USAGE};
use vyasa_ai_eval::{freshness, import, tasks};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [command, dir] = args.as_slice() {
        if command == "replay" {
            return finish(tasks::replay_all(dir.as_ref(), &mut std::io::stdout()));
        }
    }
    if let [command, file] = args.as_slice() {
        if command == "freshness" {
            return finish(
                std::fs::read_to_string(file)
                    .map_err(|e| format!("{file}: {e}"))
                    .and_then(|set| freshness::run_set(&set, &mut std::io::stdout())),
            );
        }
    }
    if let [command, file] = args.as_slice() {
        if command == "import" {
            return finish(
                std::fs::read_to_string(file)
                    .map_err(|e| format!("{file}: {e}"))
                    .and_then(|set| import::run_set(&set, &mut std::io::stdout())),
            );
        }
    }
    let options = match parse(&args) {
        Ok(options) => options,
        Err(why) => {
            eprintln!("{why}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let env = |name: &str| std::env::var(name).ok();
    finish(execute(&options, &env, &mut std::io::stdout()))
}

fn finish(result: Result<(), String>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("{why}");
            ExitCode::FAILURE
        }
    }
}
