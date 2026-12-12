//! The secretary's model (`POST say`): `claude -p` with no tools, as the summarizer runs, on the
//! summarizer's model (`summarize.model`, haiku by default). A spare is kept started from the first
//! `say` on (`ottospace_agents::spare`), so a request skips the CLI's start; it goes with the
//! listener. In a test run, the program `OTTOSPACE_SECRETARY` stands for it, or none — unless
//! `OTTOSPACE_VOICE_REAL` asks for the real one (a private instance a person talks to from a headset).

use std::process::Command;
use std::sync::{Arc, Mutex};

use ottospace_agents::spare::{self, Spares};
use ottospace_remote::say::Secretary;

use crate::dictate_card::{answer, no_tools_command, no_tools_run};

const NAME: &str = "ottospace-secretary";

/// One call at a time, across listeners too (a restarted one has its own spare): a crowd of clips
/// starts no crowd of CLIs.
static ONE: Mutex<()> = Mutex::new(());

pub(crate) fn secretary() -> Secretary {
    if std::env::var_os("OTTOSPACE_E2E").is_some() && std::env::var_os("OTTOSPACE_VOICE_REAL").is_none() {
        let stand_in = std::env::var_os("OTTOSPACE_SECRETARY");
        return Arc::new(move |input| match &stand_in {
            Some(program) => answer(Command::new(program), input),
            None => Err("no secretary in a test run".into()),
        });
    }
    let spares = Mutex::new(Spares::new(spare::DEADLINE, spare::WARMUP));
    Arc::new(move |input| {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        // The user's own `claude`, never a test run's stand-in (`talk::shell_run`'s).
        let cold = || {
            let argv = crate::task_names::argv(ottospace_agents::secretary::claude)?;
            let (script, args) = ottospace_core::agents::shell_run(argv.program, &argv.args, None);
            no_tools_run(script, args, None, input, NAME)
        };
        let start = || {
            let argv = crate::task_names::argv(ottospace_agents::secretary::spare).ok()?;
            let (script, args) = ottospace_core::agents::shell_run(argv.program, &argv.args, None);
            Some((args.clone(), no_tools_command(script, args, None, NAME).ok()?))
        };
        spares.lock().unwrap_or_else(|e| e.into_inner()).ask(start, input, cold)
    })
}
