pub mod aliases;
pub mod biome;
pub mod coverage;
pub mod data;
pub mod depth;
pub mod editor_glob;
pub mod effects;
pub mod eslint;
pub mod evaluate;
pub mod evaluator;
pub mod family;
pub mod find;
pub mod glob;
pub mod layers;
pub mod module;
pub mod object;
pub mod override_glob;
pub mod oxlint;
pub mod references;
pub mod syntax;
mod token_glob;
pub mod width;
pub mod yaml;

use std::sync::Arc;

use coverage::{Setting, Target};
use family::Decision;
use find::Manifests;

use crate::directories::Directories;
use crate::languages::BracesSetting;
use crate::languages::javascript::entry::ENTRY;
use crate::memo::Memo;
use crate::paths::{dirname, extname, is_absolute, resolve};

#[derive(Clone)]
enum Folder {
    Settled(BracesSetting),
    PerFile,
}

pub struct Memos {
    directories: Arc<Directories>,
    folders: Memo<Target, Folder>,
    evaluator: evaluator::Shared,
    manifests: Arc<Manifests>,
    width: width::Cached,
}

impl Memos {
    pub fn directories(&self) -> &Arc<Directories> {
        &self.directories
    }
}

impl Default for Memos {
    fn default() -> Self {
        let manifests: Arc<Manifests> = Arc::default();
        Self {
            directories: Arc::default(),
            folders: Memo::default(),
            evaluator: evaluator::Shared::new(manifests.clone()),
            manifests,
            width: width::Cached::default(),
        }
    }
}

const KEPT: BracesSetting = BracesSetting {
    enforced: true,
    unread: Vec::new(),
};

pub fn brace_decisions(target: &Target, memos: &Memos) -> std::io::Result<Vec<Decision>> {
    read_decisions(target, memos).map(|(decisions, _)| decisions)
}

fn read_decisions(target: &Target, memos: &Memos) -> std::io::Result<(Vec<Decision>, bool)> {
    let absolute = if is_absolute(&target.dir) {
        resolve("/", &target.dir)
    } else {
        resolve(&std::env::current_dir()?.to_string_lossy(), &target.dir)
    };

    let resolved = Target {
        dir: memos.directories.real_directory(&absolute)?,
        name: target.name.clone(),
    };

    Ok(evaluator::decisions(
        &resolved,
        &memos.directories,
        &memos.evaluator,
    ))
}

pub fn braces_setting(path: &str, memos: &Memos) -> BracesSetting {
    let extension = extname(path);
    if ENTRY.extensions.contains(&extension) {
        let folder = Target::files_in(dirname(path), Some(extension));
        if let Folder::Settled(setting) = memos
            .folders
            .get(&folder, || folder_setting(&folder, memos))
        {
            return setting;
        }
    }

    brace_decisions(&Target::file(path), memos).map_or(KEPT, |decisions| settled(&decisions))
}

fn folder_setting(folder: &Target, memos: &Memos) -> Folder {
    match read_decisions(folder, memos) {
        Ok((_, true)) => Folder::PerFile,
        Ok((decisions, false)) => Folder::Settled(settled(&decisions)),
        Err(_) => Folder::Settled(KEPT),
    }
}

fn settled(decisions: &[Decision]) -> BracesSetting {
    let enforced = decisions
        .iter()
        .any(|decision| decision.setting != Setting::Off);

    let unread = if decisions
        .iter()
        .any(|decision| decision.setting == Setting::On)
    {
        Vec::new()
    } else {
        decisions
            .iter()
            .filter(|decision| decision.setting == Setting::Unknown)
            .flat_map(|decision| decision.files.iter().cloned())
            .collect()
    };

    BracesSetting { enforced, unread }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod growth_tests;
