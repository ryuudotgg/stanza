use std::rc::Rc;

use crate::files::{Git, Repositories};
use crate::languages::Memos;

pub struct RunSession {
    pub git: Rc<Git>,
    pub memos: Memos,
}

impl RunSession {
    pub fn start() -> Self {
        Self::of(Git::start())
    }

    fn of(git: Git) -> Self {
        RunSession {
            git: Rc::new(git),
            memos: Memos::default(),
        }
    }

    pub fn repositories(&self) -> Repositories {
        Repositories::new(self.git.clone(), self.memos.directories().clone())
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
        assert!(!first.memos.directories().holds(dir, ".prettierrc.json"));

        scratch.write(".prettierrc.json", "{}");
        assert!(!first.memos.directories().holds(dir, ".prettierrc.json"));
        assert!(
            RunSession::at(dir, &[])
                .memos
                .directories()
                .holds(dir, ".prettierrc.json")
        );
    }
}
