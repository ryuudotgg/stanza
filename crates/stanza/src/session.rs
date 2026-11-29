use std::rc::Rc;
use std::sync::Arc;

use crate::directories::Directories;
use crate::files::{Git, Repositories};

pub struct RunSession {
    pub git: Rc<Git>,
    pub directories: Arc<Directories>,
}

impl RunSession {
    pub fn start() -> Self {
        Self::of(Git::start())
    }

    fn of(git: Git) -> Self {
        RunSession {
            git: Rc::new(git),
            directories: Arc::default(),
        }
    }

    pub fn repositories(&self) -> Repositories {
        Repositories::new(self.git.clone(), self.directories.clone())
    }

    #[cfg(test)]
    pub fn at(start: &str, variables: &[(&str, &str)]) -> Self {
        let variables = variables
            .iter()
            .map(|(name, value)| ((*name).into(), (*value).into()));

        Self::of(Git::at(Some(start.into()), variables))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::scratch::Scratch;

    #[test]
    fn session_directory_isolation() {
        let scratch = Scratch::new("session-directories");
        let dir = scratch.path();
        let first = RunSession::at(dir, &[]);
        assert!(!first.directories.holds(dir, ".prettierrc.json"));

        scratch.write(".prettierrc.json", "{}");
        assert!(!first.directories.holds(dir, ".prettierrc.json"));
        assert!(
            RunSession::at(dir, &[])
                .directories
                .holds(dir, ".prettierrc.json")
        );
    }
}
