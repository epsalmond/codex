//! User preferences and packaged resources for the fork's wait-for guidance.

use std::fs;
use std::io;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use codex_utils_absolute_path::AbsolutePathBuf;

use crate::InstallContext;

const SKILL_RESOURCE: &str = "shake-skills/codex-shake-wait-for/SKILL.md";
const GUIDANCE_CHOICE: &str = "wait-for-guidance-v1";
const GUIDANCE_SEEN: &str = "wait-for-guidance-v1-seen";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitForGuidance {
    Bundled,
    Existing,
    Skip,
}

impl WaitForGuidance {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bundled => "bundled",
            Self::Existing => "existing",
            Self::Skip => "skip",
        }
    }
}

pub fn state_directory() -> io::Result<PathBuf> {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(dirs::state_dir)
        .or_else(|| dirs::home_dir().map(|home| home.join(".local/state")))
        .map(|directory| directory.join("codex-shake"))
        .ok_or_else(|| io::Error::other("set XDG_STATE_HOME to an absolute state directory"))
}

pub fn has_wait_for_skill(install: &InstallContext) -> bool {
    cfg!(unix) && install.bundled_resource(SKILL_RESOURCE).is_some()
}

/// System skill root, only present if explicitly selected and bundled by the package.
pub fn wait_for_skill_root(install: &InstallContext) -> Option<AbsolutePathBuf> {
    wait_for_skill_root_in(install, &state_directory().ok()?)
}

fn wait_for_skill_root_in(install: &InstallContext, state: &Path) -> Option<AbsolutePathBuf> {
    if !cfg!(unix) || !bundled_guidance_selected(state) {
        return None;
    }
    install.bundled_resource(SKILL_RESOURCE)?.parent()?.parent()
}

pub fn set_wait_for_guidance(choice: WaitForGuidance) -> io::Result<()> {
    store_wait_for_guidance(&state_directory()?, choice)
}

/// Claim the user-facing notice before showing it, including across concurrent TUIs.
/// Preference or filesystem errors leave the notice suppressed.
pub fn should_show_wait_for_guidance(install: &InstallContext) -> bool {
    if !has_wait_for_skill(install) {
        return false;
    }
    state_directory().is_ok_and(|state| claim_guidance_notice(&state).unwrap_or(false))
}

fn bundled_guidance_selected(state: &Path) -> bool {
    fs::read_to_string(state.join(GUIDANCE_CHOICE)).is_ok_and(|choice| choice == "bundled\n")
}

fn store_wait_for_guidance(state: &Path, choice: WaitForGuidance) -> io::Result<()> {
    create_state_directory(state)?;
    let mut file = tempfile::NamedTempFile::new_in(state)?;
    writeln!(file, "{}", choice.as_str())?;
    file.persist(state.join(GUIDANCE_CHOICE))?;
    Ok(())
}

fn claim_guidance_notice(state: &Path) -> io::Result<bool> {
    if state.join(GUIDANCE_CHOICE).try_exists()? {
        return Ok(false);
    }
    create_state_directory(state)?;
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(state.join(GUIDANCE_SEEN))
    {
        Ok(_) => Ok(!state.join(GUIDANCE_CHOICE).try_exists()?),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
    }
}

fn create_state_directory(path: &Path) -> io::Result<()> {
    let mut directory = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        directory.mode(0o700);
    }
    directory.recursive(true).create(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn skill_is_only_discovered_from_an_opted_in_package() -> io::Result<()> {
        let package = tempfile::TempDir::new()?;
        let state = package.path().join("state");
        let executable = package.path().join("bin/codex");
        let resource = package.path().join("codex-resources").join(SKILL_RESOURCE);
        fs::create_dir_all(package.path().join("bin"))?;
        fs::create_dir_all(resource.parent().expect("skill directory"))?;
        fs::write(
            package.path().join("codex-package.json"),
            r#"{"version":"0.0.0"}"#,
        )?;
        fs::write(&executable, "")?;
        fs::write(&resource, "# Test skill")?;
        let install = InstallContext::from_exe(false, Some(&executable), None);
        assert!(has_wait_for_skill(&install));
        assert!(wait_for_skill_root_in(&install, &state).is_none());
        store_wait_for_guidance(&state, WaitForGuidance::Bundled)?;
        assert_eq!(
            wait_for_skill_root_in(&install, &state).map(AbsolutePathBuf::into_path_buf),
            Some(
                package
                    .path()
                    .canonicalize()?
                    .join("codex-resources/shake-skills")
            )
        );
        fs::remove_file(resource)?;
        assert!(wait_for_skill_root_in(&install, &state).is_none());
        Ok(())
    }

    #[test]
    fn notice_can_be_claimed_once_and_an_explicit_choice_suppresses_it() -> io::Result<()> {
        let temporary = tempfile::TempDir::new()?;
        for choice in [
            WaitForGuidance::Bundled,
            WaitForGuidance::Existing,
            WaitForGuidance::Skip,
        ] {
            let root = temporary.path().join(choice.as_str());
            store_wait_for_guidance(&root, choice)?;
            assert!(!claim_guidance_notice(&root)?);
            assert_eq!(
                bundled_guidance_selected(&root),
                choice == WaitForGuidance::Bundled
            );
        }
        let unset = temporary.path().join("unset");
        assert!(claim_guidance_notice(&unset)?);
        assert!(!claim_guidance_notice(&unset)?);
        assert!(!bundled_guidance_selected(&unset));
        Ok(())
    }
}
