//! Node-RED library API handlers. All entry paths are relative to the nodes directory.

use crate::handlers::WebState;
use axum::{Extension, Json, extract::Path, http::StatusCode, response::IntoResponse};
use cap_fs_ext::DirExt;
use cap_std::{ambient_authority, fs::Dir};
use serde_json::{Value, json};
use std::{io, path::PathBuf, sync::Arc};

fn check_path(value: &str) -> io::Result<()> {
    if value.split('/').any(|part| part.is_empty() || matches!(part, "." | "..") || part.contains(['\\', ':', '\0'])) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "Invalid library path"));
    }
    Ok(())
}

fn nodes_dir(static_dir: PathBuf, create: bool) -> io::Result<Dir> {
    if create {
        std::fs::create_dir_all(&static_dir)?;
    }
    let assets = Dir::open_ambient_dir(static_dir, ambient_authority())?;
    if create {
        match assets.create_dir("nodes") {
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            result => result?,
        }
    }
    assets.open_dir_nofollow("nodes")
}

async fn library_io<T: Send + 'static>(
    operation: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T, StatusCode> {
    tokio::task::spawn_blocking(operation).await.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?.map_err(
        |err| match err.kind() {
            io::ErrorKind::NotFound => StatusCode::NOT_FOUND,
            io::ErrorKind::PermissionDenied => StatusCode::FORBIDDEN,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        },
    )
}

pub async fn get_library_entries(
    Extension(state): Extension<Arc<WebState>>,
    Path(lib_type): Path<String>,
) -> Result<Json<Value>, StatusCode> {
    let examples = lib_type == "examples/flows" || lib_type.starts_with("examples/flows/");
    let result = library_io(move || {
        check_path(&lib_type)?;
        let nodes = nodes_dir(state.static_dir.clone(), false)?;
        let mut entries = Vec::new();
        if lib_type == "examples/flows" {
            for entry in nodes.entries()? {
                let entry = entry?;
                let name = entry.file_name();
                if nodes.is_dir(PathBuf::from(&name).join("examples/flows")) {
                    entries.push(name.to_string_lossy().into_owned());
                }
            }
        } else if let Some(pkg) = lib_type.strip_prefix("examples/flows/") {
            for entry in nodes.read_dir(PathBuf::from(pkg).join("examples/flows"))? {
                entries.push(entry?.file_name().to_string_lossy().into_owned());
            }
        } else {
            for entry in nodes.read_dir(&lib_type)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if kind.is_file() {
                    entries.push(name);
                } else if kind.is_dir() {
                    entries.push(format!("{name}/"));
                }
            }
        }
        Ok(entries)
    })
    .await;
    let entries = match result {
        Err(StatusCode::NOT_FOUND) => Vec::new(),
        other => other?,
    };
    Ok(Json(if examples { json!(entries) } else { json!({ "files": entries }) }))
}

pub async fn get_library_entry(
    Extension(state): Extension<Arc<WebState>>,
    Path((lib_type, name)): Path<(String, String)>,
) -> Result<impl IntoResponse, StatusCode> {
    let content = library_io(move || {
        check_path(&lib_type)?;
        check_path(&name)?;
        nodes_dir(state.static_dir.clone(), false)?.open_dir(&lib_type)?.read_to_string(name)
    })
    .await?;
    Ok(([(axum::http::header::CONTENT_TYPE, "text/plain")], content))
}

pub async fn post_library_entry(
    Extension(state): Extension<Arc<WebState>>,
    Path((lib_type, name)): Path<(String, String)>,
    body: String,
) -> Result<impl IntoResponse, StatusCode> {
    library_io(move || {
        check_path(&lib_type)?;
        check_path(&name)?;
        let nodes = nodes_dir(state.static_dir.clone(), true)?;
        nodes.create_dir_all(&lib_type)?;
        let library = nodes.open_dir(&lib_type)?;
        let path = std::path::Path::new(&name);
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            library.create_dir_all(parent)?;
        }
        library.write(path, body.as_bytes())
    })
    .await?;
    Ok("Saved")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_entry_names_are_relative_components() {
        assert!(check_path("examples/flows/demo.json").is_ok());
        for name in ["", ".", "..", "/name", "a//b", "C:name", "a\\b"] {
            assert!(check_path(name).is_err());
        }
    }
}
