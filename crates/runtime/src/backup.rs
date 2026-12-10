//! Local backup and restore for Sunbird plugin installations and settings.

use std::{
   fs,
   io,
   path::Path,
};

use base64::{
   Engine as _,
   engine::general_purpose::STANDARD,
};
use serde::{
   Deserialize,
   Serialize,
};
use serde_json::{
   Map,
   Value,
};

use crate::{
   STATE,
   atomic_file,
   save_source,
   save_wasm,
};

pub const BACKUP_FORMAT: &str = "sunbird-plugin-backup";
pub const BACKUP_VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
pub struct Backup {
   pub format: String,
   pub version: u32,
   pub created_at: String,
   pub include_sources: bool,
   pub include_settings: bool,
   pub plugins: Vec<BackupPlugin>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BackupPlugin {
   pub name: String,
   pub enabled: bool,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub js_source: Option<String>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub wasm_base64: Option<String>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub storage: Option<Value>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub settings: Option<Value>,
}

#[derive(Debug, Default, Serialize)]
pub struct RestoreResult {
   pub installed: usize,
   pub skipped: usize,
   pub failed: usize,
}

#[derive(Debug)]
pub enum BackupError {
   Json(serde_json::Error),
   Format,
   Io(io::Error),
   Base64(String),
}

impl std::fmt::Display for BackupError {
   fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
      match self {
         Self::Json(err) => write!(formatter, "invalid backup JSON: {err}"),
         Self::Format => formatter.write_str("unsupported backup format"),
         Self::Io(err) => write!(formatter, "could not read backup data: {err}"),
         Self::Base64(err) => write!(formatter, "invalid base64 plugin: {err}"),
      }
   }
}

impl std::error::Error for BackupError {}

impl From<serde_json::Error> for BackupError {
   fn from(error: serde_json::Error) -> Self {
      Self::Json(error)
   }
}

impl From<io::Error> for BackupError {
   fn from(error: io::Error) -> Self {
      Self::Io(error)
   }
}

fn read_json(path: &Path) -> Result<Option<Value>, io::Error> {
   match fs::read(path) {
      Ok(bytes) => serde_json::from_slice(&bytes)
         .map(Some)
         .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err)),
      Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
      Err(err) => Err(err),
   }
}

pub fn export_backup(
   include_sources: bool,
   include_settings: bool,
   selected: Option<&[String]>,
) -> Result<Backup, BackupError> {
   let state = STATE.get().ok_or_else(|| {
      io::Error::new(io::ErrorKind::NotConnected, "runtime is not started")
   })?;
   let choices = read_json(&state.choices_path())?;
   let mut plugins = Vec::new();

   for plugin in crate::plugins() {
      if let Some(selected) = selected
         && !selected.iter().any(|name| name == &plugin.name)
      {
         continue;
      }

      let js_source = if include_sources && plugin.installed {
         let js_path = state.plugins_dir().join(format!("{}.js", plugin.name));
         fs::read_to_string(&js_path).ok()
      } else {
         None
      };
      let wasm_base64 = if include_sources && plugin.installed {
         let wasm_path = state.plugins_dir().join(format!("{}.wasm", plugin.name));
         match fs::read(&wasm_path) {
            Ok(bytes) => Some(STANDARD.encode(bytes)),
            Err(_) => None,
         }
      } else {
         None
      };
      let storage = if include_settings {
         read_json(&state.storage_path(&plugin.name))?
      } else {
         None
      };
      let settings = if include_settings {
         let mut settings = choices
            .as_ref()
            .and_then(|value| value.get("settings"))
            .and_then(Value::as_object)
            .and_then(|settings| settings.get(&plugin.name))
            .and_then(Value::as_object)
            .cloned();
         if let Some(settings) = settings.as_mut() {
            for setting in &plugin.settings {
               if matches!(&setting.control, crate::Control::Secret(_)) {
                  settings.remove(&setting.key);
               }
            }
         }
         settings.map(Value::Object)
      } else {
         None
      };

      plugins.push(BackupPlugin {
         name: plugin.name,
         enabled: plugin.state.is_on(),
         js_source,
         wasm_base64,
         storage,
         settings,
      });
   }

   Ok(Backup {
      format: BACKUP_FORMAT.to_owned(),
      version: BACKUP_VERSION,
      created_at: format_timestamp(),
      include_sources,
      include_settings,
      plugins,
   })
}

fn format_timestamp() -> String {
   use std::time::{
      SystemTime,
      UNIX_EPOCH,
   };
   let secs = SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .unwrap_or_default()
      .as_secs();
   secs.to_string()
}

pub fn parse_backup(bytes: &[u8]) -> Result<Backup, BackupError> {
   let backup: Backup = serde_json::from_slice(bytes)?;
   if backup.format != BACKUP_FORMAT || backup.version != BACKUP_VERSION {
      return Err(BackupError::Format);
   }
   Ok(backup)
}

pub fn restore_backup(
   backup: &Backup,
   selected: Option<&[String]>,
) -> Result<RestoreResult, BackupError> {
   let state = STATE.get().ok_or_else(|| {
      io::Error::new(io::ErrorKind::NotConnected, "runtime is not started")
   })?;
   let existing: std::collections::HashSet<String> =
      crate::plugins().into_iter().map(|plugin| plugin.name).collect();
   let mut newly_installed = std::collections::HashSet::new();
   let mut result = RestoreResult::default();

   for entry in &backup.plugins {
      if let Some(selected) = selected
         && !selected.iter().any(|name| name == &entry.name)
      {
         continue;
      }
      if existing.contains(&entry.name) {
         result.skipped += 1;
         continue;
      }

      let installed = if let Some(js) = &entry.js_source {
         save_source(&entry.name, js.clone()).is_ok()
      } else if let Some(wasm) = &entry.wasm_base64 {
         match STANDARD.decode(wasm) {
            Ok(bytes) => save_wasm(&entry.name, bytes).is_ok(),
            Err(err) => {
               log::error!("backup: invalid wasm for {}: {err}", entry.name);
               false
            },
         }
      } else {
         false
      };

      if !installed {
         result.failed += 1;
         continue;
      }

      crate::set_enabled(&entry.name, entry.enabled);

      if backup.include_settings {
         if let Some(storage) = &entry.storage {
            let path = state.storage_path(&entry.name);
            if let Some(parent) = path.parent() {
               fs::create_dir_all(parent)?;
            }
            let json = serde_json::to_vec(storage)?;
            atomic_file::write_if_changed(&path, &json)
               .map_err(|err| io::Error::new(io::ErrorKind::WriteZero, err))?;
         }
      }

      result.installed += 1;
      newly_installed.insert(entry.name.clone());
   }

   merge_backup_choices(state, backup, selected, &newly_installed)?;
   Ok(result)
}

fn merge_backup_choices(
   state: &crate::State,
   backup: &Backup,
   selected: Option<&[String]>,
   newly_installed: &std::collections::HashSet<String>,
) -> Result<(), BackupError> {
   if !backup.include_settings {
      return Ok(());
   }

   let path = state.choices_path();
   let mut root = read_json(&path)?.unwrap_or_else(|| Value::Object(Map::new()));
   let object = root.as_object_mut().ok_or_else(|| {
      io::Error::new(io::ErrorKind::InvalidData, "plugins.json must be a JSON object")
   })?;
   let settings = object
      .entry("settings")
      .or_insert_with(|| Value::Object(Map::new()))
      .as_object_mut()
      .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "settings must be a JSON object"))?;

   for entry in &backup.plugins {
      if let Some(selected) = selected
         && !selected.iter().any(|name| name == &entry.name)
      {
         continue;
      }
      if !newly_installed.contains(&entry.name) {
         continue;
      }
      if let Some(plugin_settings) = &entry.settings {
         settings.insert(entry.name.clone(), plugin_settings.clone());
      }
   }

   let json = serde_json::to_vec_pretty(&root)?;
   atomic_file::write_if_changed(&path, &json)
      .map_err(|err| io::Error::new(io::ErrorKind::WriteZero, err))?;
   Ok(())
}
