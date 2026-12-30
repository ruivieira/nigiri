use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Counts the Lua thread discovers while loading, readable from the event
/// loop without a round-trip.
#[derive(Default)]
pub struct StartupStats {
    skills: AtomicUsize,
    plugins: AtomicUsize,
}

/// One read of [`StartupStats`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StartupCounts {
    pub skills: usize,
    pub plugins: usize,
}

impl StartupStats {
    pub fn counts(&self) -> StartupCounts {
        StartupCounts {
            skills: self.skills.load(Ordering::Relaxed),
            plugins: self.plugins.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn set_skills(&self, skills: usize) {
        self.skills.store(skills, Ordering::Relaxed);
    }

    pub(crate) fn set_plugins(&self, plugins: usize) {
        self.plugins.store(plugins, Ordering::Relaxed);
    }
}

/// A plugin's reported skill counts, keyed by plugin so unlinking one drops
/// only its own contribution.
#[derive(Default)]
pub(crate) struct PluginSkills(HashMap<Arc<str>, usize>);

impl PluginSkills {
    pub(crate) fn set(&mut self, plugin: Arc<str>, skills: usize) -> usize {
        self.0.insert(plugin, skills);
        self.total()
    }

    pub(crate) fn remove(&mut self, plugin: &str) -> Option<usize> {
        self.0.remove(plugin).map(|_| self.total())
    }

    fn total(&self) -> usize {
        self.0.values().sum()
    }
}
