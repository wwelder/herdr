//! Voice authority comes from the kernel, never a process name, argv, agent
//! hint or screen. A wrapper's lifetime can span multiple conversations.
use std::path::Path;

use crate::api::schema::AgyPin;
use crate::platform;

impl AgyPin {
    pub(crate) fn resolve(shell: u32) -> Option<Self> {
        let foreground = platform::foreground_process_group_id(shell)?;
        let members = platform::voice_group_members(foreground)?;
        let pin = Self::select(members.into_iter(), |pid| {
            Some((
                platform::process_start_token(pid)?,
                platform::process_executable(pid)?,
            ))
        })?;
        let group = platform::live_pane_process_group(shell, pin.pid, pin.start)?;
        (group == foreground && platform::foreground_process_group_id(shell) == Some(group))
            .then_some(pin)
    }

    fn select(
        members: impl Iterator<Item = u32>,
        identity: impl Fn(u32) -> Option<(u64, String)>,
    ) -> Option<Self> {
        let mut pin = None;
        for pid in members {
            // An unreadable member could be a second agy. Require evidence
            // for uniqueness before submitting anything to this foreground job.
            let (start, executable) = identity(pid)?;
            let path = Path::new(&executable);
            if !path.is_absolute() {
                return None;
            }
            if !crate::detect::is_antigravity_executable(path.file_name()?.to_str()?) {
                continue;
            }
            if pin.is_some() {
                return None;
            }
            pin = Some(Self {
                pid,
                start,
                executable,
            });
        }
        pin
    }

    pub(crate) fn matches(&self, shell: Option<u32>) -> bool {
        #[cfg(test)]
        if shell.is_none() {
            return self.pid == 0 && self.start == 0 && self.executable == "/test/agy";
        }
        // Resolve again: a second agy in the same foreground group makes
        // the terminal ambiguous even while the original pid is still alive.
        shell.and_then(Self::resolve).as_ref() == Some(self)
    }

    pub(crate) fn alive(&self) -> bool {
        platform::process_executable(self.pid).as_ref() == Some(&self.executable)
            && platform::process_start_token(self.pid) == Some(self.start)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_pin_ignores_hinted_wrappers_and_rejects_replacements_in_the_same_group() {
        // Even if every member inherits HERDR_AGENT=agy, only the image counts.
        let group = |pid, start, path: &str| {
            AgyPin::select([20, pid].into_iter(), |member| {
                if member == 20 {
                    Some((10, "/bin/wrapper".into()))
                } else {
                    Some((start, path.to_owned()))
                }
            })
        };
        let pin = group(21, 11, "/opt/agy").unwrap();
        assert_eq!(pin.pid, 21);
        assert_ne!(Some(&pin), group(22, 12, "/opt/agy").as_ref());
        assert_ne!(Some(&pin), group(21, 12, "/opt/agy").as_ref());
        assert_ne!(Some(&pin), group(21, 11, "/other/agy").as_ref());
        for name in ["antigravity", "antigravity-cli"] {
            assert!(group(21, 11, &format!("/opt/{name}")).is_some());
        }
        for path in ["/opt/agy-wrapper", "/bin/agy.js", "agy", "/bin/sh"] {
            assert!(group(21, 11, path).is_none());
        }
        assert!(AgyPin::select([20].into_iter(), |_| None).is_none());
        assert!(AgyPin::select([20, 21].into_iter(), |pid| {
            (pid == 20).then_some((10, "/bin/agy".into()))
        })
        .is_none());
        assert!(AgyPin::select([20, 21].into_iter(), |_| Some((10, "/bin/agy".into()))).is_none());
    }

    #[test]
    fn voice_pin_cannot_be_inferred_from_an_unverified_process() {
        assert!(AgyPin::resolve(0).is_none());
        let pid = std::process::id();
        assert_ne!(
            Path::new(&platform::process_executable(pid).unwrap())
                .file_name()
                .unwrap(),
            "agy"
        );
    }
}
