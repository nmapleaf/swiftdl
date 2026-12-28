//! Sleep and shutdown when all downloads finish: the action, the platform
//! command, and the 60-second cancel countdown that runs before it.

use serde::Serialize;
use std::process::Command;

/// Seconds the user gets to cancel before the computer sleeps or shuts down.
const SECONDS: u32 = 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Sleep,
    Shutdown,
}

impl Action {
    pub fn from_setting(s: &str) -> Option<Self> {
        match s {
            "sleep" => Some(Self::Sleep),
            "shutdown" => Some(Self::Shutdown),
            _ => None,
        }
    }

    pub fn setting(self) -> &'static str {
        match self {
            Self::Sleep => "sleep",
            Self::Shutdown => "shutdown",
        }
    }

    pub fn command(self) -> Option<Command> {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            match self {
                Self::Sleep => None,
                Self::Shutdown => {
                    let mut c = Command::new("shutdown");
                    // SwiftDL owns the 60-second countdown, so shut down now.
                    c.args(["/s", "/t", "0"]);
                    c.creation_flags(0x0800_0000);
                    Some(c)
                }
            }
        }
        #[cfg(target_os = "macos")]
        {
            let mut cmd = Command::new(match self {
                Self::Sleep => "pmset",
                Self::Shutdown => "osascript",
            });
            match self {
                Self::Sleep => {
                    cmd.arg("sleepnow");
                }
                Self::Shutdown => {
                    cmd.args(["-e", "tell app \"System Events\" to shut down"]);
                }
            }
            Some(cmd)
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let mut cmd = Command::new("systemctl");
            cmd.arg(match self {
                Self::Sleep => "suspend",
                Self::Shutdown => "poweroff",
            });
            Some(cmd)
        }
    }

    /// Runs the action. Windows sleep calls the power-profile API directly
    /// instead of the unreliable `rundll32 powrprof.dll,SetSuspendState`.
    pub fn execute(self) -> std::io::Result<()> {
        #[cfg(windows)]
        if self == Self::Sleep {
            return suspend_windows();
        }
        let mut cmd = self.command().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "no command for this power action",
            )
        })?;
        cmd.spawn().map(|_| ())
    }
}

#[cfg(windows)]
fn suspend_windows() -> std::io::Result<()> {
    #[link(name = "powrprof")]
    unsafe extern "system" {
        fn SetSuspendState(hibernate: u8, force_critical: u8, disable_wake_event: u8) -> u8;
    }
    let ok = unsafe { SetSuspendState(0, 0, 0) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Countdown {
    pub action: Action,
    pub left: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Wait,
    Busy,
    Go,
}

impl Countdown {
    pub fn new(action: Action) -> Self {
        Self {
            action,
            left: SECONDS,
        }
    }

    /// Advances one awake second. A running or queued download cancels the
    /// power action without consuming a second.
    pub fn step(&mut self, idle: bool) -> Step {
        if !idle {
            return Step::Busy;
        }
        self.left = self.left.saturating_sub(1);
        if self.left == 0 {
            Step::Go
        } else {
            Step::Wait
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct PowerEvent {
    pub id: u64,
    pub countdown: Option<Countdown>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn args(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn counts_down_sixty_awake_seconds_then_goes() {
        let mut countdown = Countdown::new(Action::Shutdown);
        assert_eq!(countdown.left, 60);
        for _ in 0..59 {
            assert_eq!(countdown.step(true), Step::Wait);
        }
        assert_eq!(countdown.left, 1);
        assert_eq!(countdown.step(true), Step::Go);
        assert_eq!(countdown.left, 0);
    }

    #[test]
    fn a_new_download_interrupts_even_on_the_last_second() {
        let mut countdown = Countdown::new(Action::Sleep);
        for _ in 0..59 {
            assert_eq!(countdown.step(true), Step::Wait);
        }
        assert_eq!(countdown.left, 1);
        assert_eq!(countdown.step(false), Step::Busy);
        assert_eq!(countdown.left, 1, "busy does not consume a second");
        assert_eq!(countdown.step(false), Step::Busy);
    }

    #[test]
    fn action_setting_round_trips_and_rejects_other_values() {
        assert_eq!(Action::from_setting("sleep"), Some(Action::Sleep));
        assert_eq!(Action::from_setting("shutdown"), Some(Action::Shutdown));
        assert_eq!(Action::Sleep.setting(), "sleep");
        assert_eq!(Action::Shutdown.setting(), "shutdown");
        for value in ["", "nothing", "close", "Sleep", "shutdown ", "suspend"] {
            assert_eq!(Action::from_setting(value), None, "{value:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn commands_for_this_platform() {
        assert!(
            Action::Sleep.command().is_none(),
            "Windows sleep uses SetSuspendState directly"
        );

        let shutdown = Action::Shutdown.command().expect("shutdown command");
        assert_eq!(shutdown.get_program(), "shutdown");
        let shutdown_args = args(&shutdown);
        assert!(shutdown_args.contains(&"/s".to_string()));
        assert!(shutdown_args.contains(&"/t".to_string()));
        assert!(shutdown_args.contains(&"0".to_string()));
        assert!(!shutdown_args.contains(&"60".to_string()));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn commands_for_this_platform() {
        let sleep = Action::Sleep.command().expect("sleep command");
        assert_eq!(sleep.get_program(), "pmset");
        assert_eq!(args(&sleep), vec!["sleepnow"]);

        let shutdown = Action::Shutdown.command().expect("shutdown command");
        assert_eq!(shutdown.get_program(), "osascript");
        assert_eq!(
            args(&shutdown),
            vec!["-e", "tell app \"System Events\" to shut down"]
        );
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn commands_for_this_platform() {
        let sleep = Action::Sleep.command().expect("sleep command");
        assert_eq!(sleep.get_program(), "systemctl");
        assert_eq!(args(&sleep), vec!["suspend"]);

        let shutdown = Action::Shutdown.command().expect("shutdown command");
        assert_eq!(shutdown.get_program(), "systemctl");
        assert_eq!(args(&shutdown), vec!["poweroff"]);
    }

    #[test]
    fn power_events_serialize_active_and_finished_states() {
        let active = PowerEvent {
            id: 7,
            countdown: Some(Countdown {
                action: Action::Shutdown,
                left: 59,
            }),
        };
        let json = serde_json::to_value(active).expect("active event serializes");
        assert_eq!(json["id"], 7);
        assert_eq!(json["countdown"]["action"], "shutdown");
        assert_eq!(json["countdown"]["left"], 59);

        let done = PowerEvent {
            id: 7,
            countdown: None,
        };
        let json = serde_json::to_value(done).expect("finished event serializes");
        assert_eq!(json["id"], 7);
        assert!(json["countdown"].is_null());
    }
}
