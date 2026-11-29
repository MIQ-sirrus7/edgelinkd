use std::{io, path::PathBuf};

use serde_json::{Map, Value};
use tokio::{fs, sync::Mutex};

type Preferences = Map<String, Value>;

#[derive(Default)]
pub(crate) struct UserSettings {
    path: Option<PathBuf>,
    values: Mutex<Option<Preferences>>,
}

impl UserSettings {
    pub(crate) fn new(user_dir: Option<PathBuf>) -> Self {
        Self { path: user_dir.map(|dir| dir.join(".edgelink-user-settings.json")), ..Self::default() }
    }

    async fn load<'a>(&self, cache: &'a mut Option<Preferences>) -> io::Result<&'a mut Preferences> {
        if let Some(values) = cache {
            return Ok(values);
        }
        let mut values = Preferences::new();
        if let Some(path) = &self.path {
            match fs::read(path).await {
                Ok(bytes) => values = serde_json::from_slice(&bytes)?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(cache.insert(values))
    }

    pub(crate) async fn get(&self) -> io::Result<Preferences> {
        let mut cache = self.values.lock().await;
        Ok(self.load(&mut cache).await?.clone())
    }

    pub(crate) async fn update(&self, changes: Preferences) -> io::Result<()> {
        let mut cache = self.values.lock().await;
        let current = self.load(&mut cache).await?;
        let mut next = current.clone();
        merge(&mut next, changes);
        if let Some(path) = &self.path {
            let temp = path.with_extension("json.tmp");
            fs::write(&temp, serde_json::to_vec(&next)?).await?;
            fs::rename(&temp, path).await?;
        }
        *current = next;
        Ok(())
    }
}

fn merge(target: &mut Preferences, changes: Preferences) {
    for (key, value) in changes {
        match (target.get_mut(&key), value) {
            (_, Value::Null) => {
                target.remove(&key);
            }
            (Some(Value::Object(existing)), Value::Object(changes)) => merge(existing, changes),
            (_, value) => {
                target.insert(key, value);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::{WebState, get_user_settings, update_user_settings};
    use axum::{Extension, Json, http::StatusCode};
    use serde_json::json;
    use std::sync::Arc;

    #[tokio::test]
    async fn editor_preferences_merge_and_survive_restart() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).await.unwrap();
        let state = || {
            let mut state = WebState::new();
            Arc::get_mut(&mut state).unwrap().user_settings = UserSettings::new(Some(dir.clone()));
            state
        };
        let editor = state();
        for change in [json!({"view":{"grid":true,"snap":true},"old":1}), json!({"view":{"grid":false},"old":null})] {
            let result =
                update_user_settings(Extension(editor.clone()), Json(change.as_object().unwrap().clone())).await;
            assert_eq!(result.unwrap(), StatusCode::NO_CONTENT);
        }
        let expected = json!({"view":{"grid":false,"snap":true}});
        assert_eq!(get_user_settings(Extension(editor)).await.unwrap().0, expected);
        assert_eq!(get_user_settings(Extension(state())).await.unwrap().0, expected);
        fs::remove_dir_all(dir).await.unwrap();
    }
}
