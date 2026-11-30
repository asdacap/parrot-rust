use super::SessionMeta;
use parrot_domain::contracts::paths::SessionDirectoryLayout;
use parrot_domain::values::identifiers::UserSessionId;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionCatalogState {
    Inactive,
    Corrupt,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionCatalogEntry {
    pub id: UserSessionId,
    pub state: SessionCatalogState,
    pub working_directory: String,
    pub root_agent_name: Option<String>,
    pub provider_id: String,
    pub model: String,
    pub selector: Option<String>,
    pub mode: Option<String>,
    pub last_opened_at: Option<String>,
    pub created_at: Option<String>,
}

impl SessionCatalogEntry {
    fn corrupt(id: UserSessionId) -> Self {
        Self {
            id,
            state: SessionCatalogState::Corrupt,
            working_directory: String::new(),
            root_agent_name: Some(String::new()),
            provider_id: String::new(),
            model: String::new(),
            selector: Some(String::new()),
            mode: Some(String::new()),
            last_opened_at: Some(String::new()),
            created_at: Some(String::new()),
        }
    }
}

/// A metadata-only list of sessions beneath one already-selected state directory.
#[derive(Clone, Debug)]
pub struct SessionCatalog {
    sessions_directory: PathBuf,
    layout: SessionDirectoryLayout,
}

impl SessionCatalog {
    pub fn new(selected_state_directory: impl Into<PathBuf>) -> Self {
        Self {
            sessions_directory: selected_state_directory.into().join("sessions"),
            layout: SessionDirectoryLayout::Managed,
        }
    }

    pub fn with_session_layout(mut self, layout: SessionDirectoryLayout) -> Self {
        self.layout = layout;
        self
    }

    pub fn find(&self, id: &UserSessionId) -> Option<SessionCatalogEntry> {
        let directory = match &self.layout {
            SessionDirectoryLayout::Managed => self.sessions_directory.join(id.value()),
            SessionDirectoryLayout::Fixed(root) => root.clone(),
        };
        if !directory.is_dir() {
            return None;
        }
        Some(
            read_entry(&directory)
                .filter(|entry| &entry.id == id)
                .unwrap_or_else(|| SessionCatalogEntry::corrupt(id.clone())),
        )
    }

    /// Invalid directory names are omitted; each valid but corrupt session is isolated.
    pub fn list(&self) -> Vec<SessionCatalogEntry> {
        if let SessionDirectoryLayout::Fixed(root) = &self.layout {
            return read_entry(root).into_iter().collect();
        }
        let entries = match fs::read_dir(&self.sessions_directory) {
            Ok(entries) => entries,
            Err(_) => return Vec::new(),
        };
        let mut listed = Vec::new();
        for entry in entries {
            let Ok(entry) = entry else {
                continue;
            };
            let directory = entry.path();
            if !directory.is_dir() {
                continue;
            }
            let Some(name) = directory.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Some(id) = UserSessionId::try_parse(name) else {
                continue;
            };
            listed.push(
                read_entry(&directory)
                    .filter(|entry| entry.id == id)
                    .unwrap_or_else(|| SessionCatalogEntry::corrupt(id)),
            );
        }
        listed
    }
}

fn read_entry(directory: &Path) -> Option<SessionCatalogEntry> {
    if is_symlink(directory) {
        return None;
    }
    let metadata_path = directory.join("meta.json");
    if is_symlink(&metadata_path) {
        return None;
    }
    let contents = fs::read_to_string(&metadata_path).ok()?;
    let metadata: SessionMeta = serde_json::from_str(&contents).ok()?;
    let id = metadata.id.as_deref().and_then(UserSessionId::try_parse)?;
    let working_directory = metadata
        .working_directory
        .as_deref()
        .filter(|value| !value.is_empty() && Path::new(value).is_absolute())?;
    let provider_id = metadata
        .provider_id
        .as_deref()
        .filter(|value| !value.is_empty())?;
    let model = metadata
        .model
        .as_deref()
        .filter(|value| !value.is_empty())?;
    Some(SessionCatalogEntry {
        id,
        state: SessionCatalogState::Inactive,
        working_directory: working_directory.to_owned(),
        root_agent_name: metadata.root_agent_name,
        provider_id: provider_id.to_owned(),
        model: model.to_owned(),
        selector: metadata.selector,
        mode: metadata.mode,
        last_opened_at: metadata.last_opened_at,
        created_at: metadata.created_at,
    })
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
}
