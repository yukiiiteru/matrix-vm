use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

use crate::{
    model::{AgentManifest, CreateAgent, CreateTask, Images, TaskLayer, TaskManifest},
    telemetry::timestamp_ms,
};

pub fn validate_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 64
            && name.as_bytes()[0].is_ascii_alphanumeric()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')),
        "invalid name {name:?}; use up to 64 letters, digits, dots, underscores or hyphens, starting with a letter or digit"
    );
    Ok(())
}

pub fn new_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "{:x}{:x}{:x}",
        time,
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

pub fn sha256(path: &Path) -> Result<String> {
    sha256_files(&[path])
}

/// Hash the concatenated bytes of the files in the specified order.
pub fn sha256_files(paths: &[&Path]) -> Result<String> {
    let mut digest = Sha256::new();
    for path in paths {
        let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
        ensure!(
            file.metadata()?.is_file(),
            "{} is not a file",
            path.display()
        );
        let mut reader = BufReader::with_capacity(64 * 1024, file);
        loop {
            let chunk = match reader.fill_buf() {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => result.with_context(|| format!("hash {}", path.display()))?,
            };
            if chunk.is_empty() {
                break;
            }
            digest.update(chunk);
            let len = chunk.len();
            reader.consume(len);
        }
    }
    Ok(faster_hex::hex_string(&digest.finalize()))
}

pub fn run(command: &mut Command) -> Result<()> {
    let output = command
        .output()
        .with_context(|| format!("run {command:?}"))?;
    ensure!(
        output.status.success(),
        "{command:?}: {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

pub fn create_erofs(source: &Path, destination: &Path) -> Result<String> {
    ensure!(
        source.is_dir(),
        "{} is not a source directory",
        source.display()
    );
    run(Command::new("mkfs.erofs").arg(destination).arg(source))?;
    sha256(destination)
}

pub fn clone_rw_disk(template: &Path, destination: &Path) -> Result<()> {
    ensure!(
        template.is_file(),
        "{} is not an ext4 template file",
        template.display()
    );
    run(Command::new("cp")
        .args(["--sparse=auto", "--reflink=auto", "--"])
        .arg(template)
        .arg(destination))
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    serde_json::from_reader(BufReader::new(file))
        .with_context(|| format!("read {}", path.display()))
}

pub fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let temp = path.with_file_name(format!(".json-{}", new_id()));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(&serde_json::to_vec_pretty(value)?)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        File::open(path.parent().context("missing JSON parent directory")?)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.with_context(|| format!("write {}", path.display()))
}

pub fn task_manifest(images: &Path, name: &str) -> Result<TaskManifest> {
    validate_name(name)?;
    let manifest: TaskManifest = read_json(&images.join("tasks").join(name).join("manifest.json"))?;
    ensure!(!manifest.layers.is_empty(), "task {name} has no layers");
    Ok(manifest)
}

pub fn agent_manifest(images: &Path, name: &str) -> Result<AgentManifest> {
    validate_name(name)?;
    read_json(&images.join("agents").join(name).join("manifest.json"))
}

pub fn create_task(images: &Path, request: CreateTask) -> Result<TaskManifest> {
    let parent = images.join("tasks");
    publish_image(&parent, &request.name, |staging, destination| {
        let layers_dir = images.join("layers");
        let mut layers = request
            .base_layers
            .iter()
            .map(|base| import_layer(&layers_dir, base))
            .collect::<Result<Vec<_>>>()?;
        let filename = format!("layer-{}.erofs", layers.len());
        let sha256 = create_erofs(&request.from_dir, &staging.join(&filename))?;
        layers.push(TaskLayer {
            path: destination.join(filename),
            sha256,
        });
        Ok(TaskManifest {
            name: request.name.clone(),
            layers,
            env: request.env,
            workdir: request.workdir,
            created_at: timestamp_ms(),
        })
    })
}

pub fn create_agent(images: &Path, request: CreateAgent) -> Result<AgentManifest> {
    let parent = images.join("agents");
    publish_image(&parent, &request.name, |staging, destination| {
        let sha256 = create_erofs(&request.from_dir, &staging.join("agent.erofs"))?;
        Ok(AgentManifest {
            name: request.name.clone(),
            path: destination.join("agent.erofs"),
            sha256,
            bin_dir: request.bin_dir,
            env: request.env,
            created_at: timestamp_ms(),
        })
    })
}

fn publish_image<T: Serialize>(
    parent: &Path,
    name: &str,
    build: impl FnOnce(&Path, &Path) -> Result<T>,
) -> Result<T> {
    validate_name(name)?;
    fs::create_dir_all(parent)?;
    let destination = parent.join(name);
    if destination.try_exists()? {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("image {name} already exists"),
        )
        .into());
    }
    let temp = parent.join(format!(".build-{}", new_id()));
    fs::create_dir(&temp)?;
    let result = (|| {
        let manifest = build(&temp, &destination)?;
        write_json(&temp.join("manifest.json"), &manifest)?;
        fs::rename(&temp, &destination).map_err(|err| {
            if err.kind() == io::ErrorKind::DirectoryNotEmpty {
                io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("image {name} already exists"),
                )
            } else {
                err
            }
        })?;
        Ok(manifest)
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&temp);
    }
    result
}

fn import_layer(layers: &Path, source: &Path) -> Result<TaskLayer> {
    ensure!(
        source.is_file(),
        "{} is not an EROFS file",
        source.display()
    );
    fs::create_dir_all(layers)?;
    let temp = layers.join(format!(".layer-{}", new_id()));
    let result = (|| {
        run(Command::new("cp")
            .args(["--sparse=always", "--reflink=auto", "--"])
            .arg(source)
            .arg(&temp))?;
        let mut file = File::open(&temp)?;
        file.seek(SeekFrom::Start(1024))?;
        let mut magic = [0; 4];
        file.read_exact(&mut magic)?;
        ensure!(
            u32::from_le_bytes(magic) == 0xe0f5_e1e2,
            "{} is not an EROFS image",
            source.display()
        );
        let sha256 = sha256(&temp)?;
        let path = layers.join(format!("{sha256}.erofs"));
        match fs::hard_link(&temp, &path) {
            Ok(()) => (),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => (),
            Err(err) => return Err(err.into()),
        }
        Ok(TaskLayer { path, sha256 })
    })();
    let _ = fs::remove_file(&temp);
    result
}

pub fn list_images(images: &Path) -> Result<Images> {
    Ok(Images {
        tasks: list_manifests(&images.join("tasks"))?,
        agents: list_manifests(&images.join("agents"))?,
    })
}

fn list_manifests<T: DeserializeOwned>(directory: &Path) -> Result<Vec<T>> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let mut manifests: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() && !entry.file_name().to_string_lossy().starts_with('.') {
            manifests.push(entry.path().join("manifest.json"));
        }
    }
    manifests.sort();
    manifests.iter().map(|path| read_json(path)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_hash_is_sha256_of_concatenated_file_bytes() -> Result<()> {
        let directory = std::env::temp_dir().join(format!("matrix-sha-{}", new_id()));
        fs::create_dir(&directory)?;
        let result = (|| {
            let config = directory.join("config.json");
            let state = directory.join("state.json");
            fs::write(&config, b"a")?;
            fs::write(&state, b"bc")?;
            let digest = sha256_files(&[&config, &state])?;
            assert_eq!(
                digest,
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
            );
            fs::write(&config, b"abc")?;
            assert_eq!(sha256(&config)?, digest);
            Ok(())
        })();
        let cleaned = fs::remove_dir_all(directory);
        result.and(cleaned.map_err(Into::into))
    }
}
