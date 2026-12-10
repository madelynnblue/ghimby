//! Keeps the machine from idle-sleeping while Claude sessions work, by holding a child process
//! that inhibits sleep: caffeinate on macOS, systemd-inhibit on Linux.

use std::process::{Child, Command, Stdio};
use std::sync::Mutex;

#[derive(Default)]
pub struct Awake {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    child: Option<Child>,
    /// Why the inhibitor couldn't start; cleared when it does.
    error: String,
}

impl Awake {
    /// Holds or releases the inhibitor. Returns whether what's shown changed.
    pub fn set(&self, on: bool) -> bool {
        let mut st = self.state.lock().unwrap();
        let before = (st.child.is_some(), st.error.clone());
        // A child that exited (killed by hand, say) no longer inhibits anything.
        if let Some(c) = st.child.as_mut()
            && !matches!(c.try_wait(), Ok(None))
        {
            st.child = None;
        }
        match (on, st.child.is_some()) {
            (true, false) => match spawn() {
                Ok(c) => {
                    st.child = Some(c);
                    st.error.clear();
                }
                Err(e) => {
                    if st.error.is_empty() {
                        tracing::warn!("keeping the machine awake: {e:#}");
                    }
                    st.error = format!("{e:#}");
                }
            },
            (false, _) => {
                if let Some(mut c) = st.child.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                st.error.clear();
            }
            _ => {}
        }
        before != (st.child.is_some(), st.error.clone())
    }

    /// The machine is being kept awake.
    pub fn held(&self) -> bool {
        self.state.lock().unwrap().child.is_some()
    }

    pub fn error(&self) -> String {
        self.state.lock().unwrap().error.clone()
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        self.set(false);
    }
}

/// This OS has an inhibitor ghimby knows how to run; elsewhere the toggle is hidden.
pub const SUPPORTED: bool = cfg!(any(target_os = "macos", target_os = "linux"));

/// The inhibitor also exits with ghimby, so a crash can't leave the machine awake.
fn spawn() -> anyhow::Result<Child> {
    let pid = std::process::id().to_string();
    let mut cmd = if cfg!(target_os = "macos") {
        let mut c = Command::new("/usr/bin/caffeinate");
        c.args(["-i", "-w", &pid]);
        c
    } else if cfg!(target_os = "linux") {
        let mut c = Command::new("systemd-inhibit");
        let tail_pid = format!("--pid={pid}");
        c.args(["--what=idle:sleep", "--who=ghimby", "--why=Claude sessions are working", "tail", &tail_pid, "-f", "/dev/null"]);
        c
    } else {
        anyhow::bail!("not supported on this OS");
    };
    Ok(cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?)
}
