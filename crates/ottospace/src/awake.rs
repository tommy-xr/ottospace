//! Stay awake, carried out (`docs/ai/awake.md`): the core's hold as power assertions, the power
//! source read for it, the user's pick written to settings. A test run holds none and reads
//! `OTTOSPACE_POWER` for the power source.

use gpui::{Context, Window};
use ottospace_core::awake::{Hold, Power, Saved};
use ottospace_core::settings::Settings;
use ottospace_core::{Action, Origin};

use crate::{Workspace, config, event_log};

/// `kIOReturnNoMemory`: what macOS answers once it holds all the assertions it can.
const NO_MEMORY: i32 = 0xe000_02bd_u32 as i32;

/// What a test run says powers the Mac: `OTTOSPACE_POWER` (`{"source":"battery","level":15}`), else
/// the adapter and no battery. `"refuse":[1,2]`: macOS refuses the first and second asks for a hold.
#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct Fixture {
    source: Power,
    level: Option<u8>,
    refuse: Vec<u64>,
}

fn fixture() -> Fixture {
    let read = std::env::var("OTTOSPACE_POWER").ok();
    read.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default()
}

/// The settings' pick, for the core: what differs from what it holds. A timed On is kept while
/// the file still says Auto.
pub fn from_settings(settings: &Settings, awake: &ottospace_core::awake::Awake) -> Vec<Action> {
    let (mode, unlocked) = Saved::read(settings.awake, settings.awake_unlocked);
    let mut actions = Vec::new();
    if mode.saved() != awake.mode.saved() {
        actions.push(Action::Awake { mode });
    }
    if unlocked != awake.unlocked {
        actions.push(Action::AwakeUnlocked { on: unlocked });
    }
    actions
}

/// The power source at launch: a battery until it is read (`read_power`), so Auto holds nothing
/// before; in a test run, what `OTTOSPACE_POWER` says.
pub fn launch_power() -> (Power, Option<u8>) {
    match std::env::var_os("OTTOSPACE_E2E") {
        Some(_) => {
            let made_up = fixture();
            (made_up.source, made_up.level)
        }
        None => (Power::Battery, None),
    }
}

impl Workspace {
    /// The model's hold carried out, if it differs from the one made: on `Effect::KeepAwake`, and
    /// about every 2 s, so a hold a step's dropped effects held, or IOKit refused, is made still.
    /// A test run holds none: it counts each.
    pub fn keep_awake(&mut self) {
        let want = self.model.awake.held;
        if want == self.awake_held && !self.awake_refused && !self.awake.lapsed() {
            return;
        }
        let made = if std::env::var_os("OTTOSPACE_E2E").is_none() {
            self.awake.hold(want)
        } else {
            let asks = u64::from(want != Hold::None);
            self.awake_asks += asks;
            if asks == 1 && fixture().refuse.contains(&self.awake_asks) {
                Err(NO_MEMORY)
            } else {
                self.awake_holds += asks;
                Ok(())
            }
        };
        // Asked again every 2 s: only the first refusal in a row is logged.
        if let Err(code) = made
            && !self.awake_refused
        {
            event_log::event("hold_refused", serde_json::json!({ "hold": want, "code": format!("{code:#x}") }));
        }
        self.awake_refused = made.is_err();
        self.awake_held = want;
    }

    /// `Effect::SaveAwake`: the user's pick, in the settings file.
    pub fn save_awake(&mut self, mode: Saved, unlocked: bool) {
        let saved = config::save_value("awake", &serde_json::json!(mode))
            .and_then(|()| config::save_value("awake_unlocked", &serde_json::json!(unlocked)));
        if let Err(why) = saved {
            self.broke(format!("{}{why}", Self::NOT_WRITTEN));
        }
    }

    /// The power source and the battery's charge, told to the core when `UsageReader` read a change.
    pub fn read_power(&mut self, window: &Window, cx: &mut Context<Self>) {
        let read = self.usage_reader.as_ref().and_then(|reader| reader.power.try_iter().last());
        if let Some((power, battery)) = read {
            drop(self.dispatch(Action::SetPower { power, battery }, Origin::System, window, cx));
        }
    }
}
