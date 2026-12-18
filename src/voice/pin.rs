//! Voice authority comes from the kernel, never a process name, argv, agent
//! hint or screen. A wrapper's lifetime can span multiple conversations.
use std::path::Path;

use crate::api::schema::AgyPin;
use crate::platform;

impl AgyPin {
    pub(crate) fn resolve(shell: u32) -> Option<Self> {
        let job = platform::foreground_job(shell)?;
        let pin = Self::select(job.processes.iter().map(|p| p.pid), |pid| {
            Some((
                platform::process_start_token(pid)?,
                platform::process_executable(pid)?,
            ))
        })?;
        pin.matches(Some(shell)).then_some(pin)
    }

    fn select(
        members: impl Iterator<Item = u32>,
        identity: impl Fn(u32) -> Option<(u64, String)>,
    ) -> Option<Self> {
        let mut candidates = members.filter_map(|pid| {
            let (start, executable) = identity(pid)?;
            let path = Path::new(&executable);
            (path.is_absolute() && path.file_name()? == "agy").then_some(Self {
                pid,
                start,
                executable,
            })
        });
        let pin = candidates.next()?;
        // Multiple agy processes in the same foreground group are ambiguous.
        candidates.next().is_none().then_some(pin)
    }

    pub(crate) fn matches(&self, shell: Option<u32>) -> bool {
        #[cfg(test)]
        if shell.is_none() {
            return self.pid == 0 && self.start == 0 && self.executable == "/test/agy";
        }
        let Some(shell) = shell else { return false };
        let Some(group) = platform::live_pane_process_group(shell, self.pid, self.start) else {
            return false;
        };
        platform::foreground_process_group_id(shell) == Some(group)
            && Path::new(&self.executable)
                .file_name()
                .is_some_and(|name| name == "agy")
            && platform::process_executable(self.pid).as_ref() == Some(&self.executable)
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
        assert!(group(21, 11, "/opt/agy-wrapper").is_none());
        assert!(AgyPin::select([20].into_iter(), |_| None).is_none());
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
