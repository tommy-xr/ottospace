//! The secretary's model (`POST say`): `claude -p` with no tools, as the summarizer runs, on the
//! summarizer's model (`summarize.model`, haiku by default). In a test run, the program
//! `OTTOSPACE_SECRETARY` stands for it, or none — unless `OTTOSPACE_VOICE_REAL` asks for the real
//! one (a private instance a person talks to from a headset).

use std::process::Command;
use std::sync::Arc;

use ottospace_remote::say::Secretary;

use crate::config;
use crate::dictate_card::{answer, no_tools_answer, no_tools_run};

const NAME: &str = "ottospace-secretary";

pub(crate) fn secretary() -> Secretary {
    let test = std::env::var_os("OTTOSPACE_E2E").is_some();
    if test && std::env::var_os("OTTOSPACE_VOICE_REAL").is_none() {
        let stand_in = std::env::var_os("OTTOSPACE_SECRETARY");
        return Arc::new(move |input| match &stand_in {
            Some(program) => answer(Command::new(program), input),
            None => Err("no secretary in a test run".into()),
        });
    }
    Arc::new(move |input| {
        let settings = config::live().summarize.clone().unwrap_or_default();
        let argv = ottospace_agents::secretary::claude(settings.model()).ok_or("summarize.model is no model")?;
        match test {
            // The user's own `claude`, not the test run's stand-ins.
            true => {
                let (script, args) = ottospace_core::agents::shell_run(argv.program, &argv.args, None);
                no_tools_run(script, args, None, input, NAME)
            }
            false => no_tools_answer(argv, input, NAME),
        }
    })
}
