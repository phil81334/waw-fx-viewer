//! Copy authored dependencies without applying the preview player's filters.

use super::{loader, model_assets, renderer, techset};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

const MAX_EFFECTS: usize = 1024;
const MAX_ASSET_BYTES: u64 = 128 * 1024 * 1024;

#[derive(Serialize)]
pub(crate) struct Report {
    folder: PathBuf,
    files: usize,
    warnings: usize,
}

fn asset_name(name: &str) -> Result<String, String> {
    let name = name.replace('\\', "/");
    for part in name.split('/') {
        let stem = part
            .split('.')
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        let device = stem.trim_end_matches(' ');
        let numbered_device = device
            .strip_prefix("COM")
            .or_else(|| device.strip_prefix("LPT"))
            .is_some_and(|number| {
                ["1", "2", "3", "4", "5", "6", "7", "8", "9", "¹", "²", "³"].contains(&number)
            });
        if part.is_empty()
            || part.ends_with(['.', ' '])
            || part.contains([':', '<', '>', '"', '|', '?', '*'])
            || part.chars().any(char::is_control)
            || matches!(device, "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
            || numbered_device
        {
            return Err(format!("Invalid asset name: {name:?}"));
        }
    }
    Ok(name)
}

fn references(element: &Value, field: &str) -> impl Iterator<Item = String> {
    loader::words(element, field)
        .into_iter()
        .filter(|name| !matches!(name.as_str(), "" | "{" | "}" | ";"))
}

struct Export<'a> {
    game: &'a Path,
    output: &'a Path,
    files: BTreeMap<String, String>,
    problems: BTreeSet<String>,
    lights: BTreeSet<String>,
    sounds: BTreeSet<String>,
    materials: BTreeSet<(String, bool)>,
    models: BTreeSet<String>,
    images: BTreeSet<String>,
    techsets: BTreeSet<String>,
    shader_cache: BTreeSet<String>,
}

impl Export<'_> {
    fn source(&self, relative: &str) -> Result<PathBuf, String> {
        let path = self.game.join(relative);
        let resolved = path.canonicalize().map_err(|error| error.to_string())?;
        if !resolved.starts_with(self.game) || !resolved.is_file() {
            return Err("Asset is not a file inside the game folder".into());
        }
        Ok(resolved)
    }

    fn write(&mut self, path: &str, source: &str, bytes: &[u8]) -> Result<(), String> {
        let key = path.to_ascii_lowercase();
        if self.files.contains_key(&key) {
            return Ok(());
        }
        let destination = self.output.join(path);
        let parent = destination.parent().ok_or("Missing export parent folder")?;
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&destination)
            .and_then(|mut file| file.write_all(bytes))
            .map_err(|error| format!("Write {path}: {error}"))?;
        self.files.insert(key, format!("{path} — {source}"));
        Ok(())
    }

    fn loose(&mut self, relative: &str) -> Result<Option<Vec<u8>>, String> {
        let bytes = match self.read_loose(relative) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.problems.insert(format!("{relative} — {error}"));
                return Ok(None);
            }
        };
        self.write(relative, "loose file", &bytes)?;
        Ok(Some(bytes))
    }

    fn read_loose(&self, relative: &str) -> Result<Vec<u8>, String> {
        let file = fs::File::open(self.source(relative)?).map_err(|error| error.to_string())?;
        let mut bytes = Vec::new();
        file.take(MAX_ASSET_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| error.to_string())?;
        if bytes.len() as u64 > MAX_ASSET_BYTES {
            return Err("Asset exceeds the export file size limit.".into());
        }
        Ok(bytes)
    }

    fn effects(&mut self, name: &str) -> Result<(), String> {
        let mut queue = VecDeque::from([name.to_owned()]);
        let mut visited = BTreeSet::new();
        while let Some(name) = queue.pop_front() {
            if !visited.insert(name.to_ascii_lowercase()) {
                continue;
            }
            if visited.len() > MAX_EFFECTS {
                self.problems
                    .insert("Child effect scan reached its 1,024-effect limit.".into());
                break;
            }
            let path = format!("raw/fx/{name}.efx");
            let Some(bytes) = self.loose(&path)? else {
                if visited.len() == 1 {
                    return Err(format!(
                        "Could not read {path}. Click Rescan and try again."
                    ));
                }
                continue;
            };
            let effect = match loader::parse_bytes(&bytes, &name) {
                Ok(effect) => effect,
                Err(error) => {
                    self.problems
                        .insert(format!("{path} — could not read references: {error}"));
                    continue;
                }
            };
            for element in effect["elements"].as_array().into_iter().flatten() {
                for field in ["runner", "fxOnDeath", "fxOnImpact", "emission"] {
                    for child in references(element, field) {
                        let mut child = child.replace('\\', "/");
                        if child.to_ascii_lowercase().ends_with(".efx") {
                            child.truncate(child.len() - 4);
                        }
                        match asset_name(&child) {
                            Ok(child) => queue.push_back(child),
                            Err(error) => {
                                self.problems.insert(format!("{name} ({field}) — {error}"));
                            }
                        }
                    }
                }
                for field in [
                    "billboardSprite",
                    "orientedSprite",
                    "tail",
                    "line",
                    "trail",
                    "cloud",
                    "decal",
                ] {
                    self.materials
                        .extend(references(element, field).map(|material| (material, false)));
                }
                self.models.extend(references(element, "model"));
                self.sounds.extend(references(element, "sound"));
                for (field, kind) in [("light", "point light"), ("spotLight", "spotlight")] {
                    if element.get(field).is_none() {
                        continue;
                    }
                    let label = loader::words(element, "name")
                        .into_iter()
                        .next()
                        .unwrap_or_default();
                    let flags = loader::words(element, "editorFlags");
                    let disabled = if flags.iter().any(|flag| flag == "disabled") {
                        " (disabled)"
                    } else {
                        ""
                    };
                    let delay = loader::words(element, "spawnDelayMsec").join(" ");
                    let life = loader::words(element, "lifeSpanMsec").join(" ");
                    self.lights.insert(format!(
                        "{name} — {label:?}: {kind}{disabled}. Spawn delay (ms, base/range): {delay}. Lifetime (ms, base/range): {life}."
                    ));
                }
            }
        }
        Ok(())
    }

    fn models(&mut self) -> Result<(), String> {
        for name in std::mem::take(&mut self.models) {
            let name = match asset_name(&name) {
                Ok(name) => name,
                Err(error) => {
                    self.problems.insert(error);
                    continue;
                }
            };
            let path = format!("raw/xmodel/{name}");
            let Some(bytes) = self.loose(&path)? else {
                continue;
            };
            match model_assets::descriptor_bytes(&bytes) {
                Ok(descriptor) => {
                    for lod in descriptor.lods {
                        match asset_name(&lod.name) {
                            Ok(lod) => {
                                self.loose(&format!("raw/xmodelsurfs/{lod}"))?;
                                self.loose(&format!("raw/xmodelparts/{lod}"))?;
                            }
                            Err(error) => {
                                self.problems.insert(format!("{path} — {error}"));
                            }
                        }
                        self.materials
                            .extend(lod.materials.into_iter().map(|material| (material, true)));
                    }
                }
                Err(error) => {
                    self.problems
                        .insert(format!("{path} — could not read LODs: {error}"));
                }
            }
        }
        Ok(())
    }

    fn materials(&mut self) -> Result<(), String> {
        for (name, model) in std::mem::take(&mut self.materials) {
            let name = match asset_name(&name) {
                Ok(name) => name,
                Err(error) => {
                    self.problems.insert(error);
                    continue;
                }
            };
            let path = format!("raw/materials/{name}");
            let Some(bytes) = self.loose(&path)? else {
                continue;
            };
            // Read every bound image, including maps unused by the viewer.
            match material_bindings(&bytes) {
                Ok((family, images)) => {
                    let prefix = if model { "mc_" } else { "" };
                    self.techsets.insert(format!("{prefix}{family}"));
                    self.images.extend(images);
                }
                Err(error) => {
                    self.problems
                        .insert(format!("{path} — could not read bindings: {error}"));
                }
            }
            let metadata = if model {
                renderer::model_material_info(self.game, &name)
            } else {
                renderer::sprite_material_info(self.game, &name)
            };
            if let Ok(metadata) = metadata {
                for key in ["vertexProgram", "pixelProgram"] {
                    if let Some(program) = metadata[key].as_str() {
                        self.shader_cache.insert(asset_name(program)?);
                    }
                }
            }
        }
        Ok(())
    }

    fn techniques(&mut self) -> Result<(), String> {
        let mut techniques = BTreeSet::new();
        for name in std::mem::take(&mut self.techsets) {
            let path = format!("raw/techsets/{name}.techset");
            let Some(bytes) = self.loose(&path)? else {
                continue;
            };
            let names = std::str::from_utf8(&bytes)
                .map_err(|error| error.to_string())
                .and_then(techset::techniques);
            match names {
                Ok(names) => techniques.extend(names.into_iter().map(str::to_owned)),
                Err(error) => {
                    self.problems
                        .insert(format!("{path} — could not read techniques: {error}"));
                }
            }
        }
        for name in techniques {
            let path = format!("raw/techniques/{name}.tech");
            let Some(bytes) = self.loose(&path)? else {
                continue;
            };
            for line in String::from_utf8_lossy(&bytes).lines() {
                if let Some(name) = quoted_directive(line, "stateMap") {
                    match asset_name(name) {
                        Ok(name) => {
                            self.loose(&format!("raw/statemaps/{name}.sm"))?;
                        }
                        Err(error) => {
                            self.problems.insert(format!("{path} — {error}"));
                        }
                    }
                }
            }
        }
        for name in std::mem::take(&mut self.shader_cache) {
            self.loose(&format!("raw/shader_bin/{name}"))?;
        }
        Ok(())
    }

    fn images(&mut self) -> Result<(), String> {
        let images = std::mem::take(&mut self.images);
        if images.is_empty() {
            return Ok(());
        }
        let sources = match renderer::installed_images(self.game) {
            Ok(sources) => sources,
            Err(error) => {
                self.problems
                    .insert(format!("Could not index main/*.iwd — {error}"));
                Default::default()
            }
        };
        let mut cache = renderer::ImageCache::default();
        for name in images {
            let member = format!("images/{name}.iwi");
            let path = format!("raw/{member}");
            if let Some(source) = sources.get(&renderer::normalized_member(&member)) {
                let bytes = source
                    .archive
                    .canonicalize()
                    .map_err(|error| error.to_string())
                    .and_then(|archive| {
                        if !archive.starts_with(self.game) {
                            return Err("Archive resolves outside the game folder".into());
                        }
                        cache.read(source).map_err(|error| error.to_string())
                    });
                match bytes {
                    Ok(bytes) => {
                        let archive = source
                            .archive
                            .strip_prefix(self.game)
                            .unwrap_or(&source.archive);
                        let origin = format!("{} → {member}", archive.display());
                        self.write(&path, &origin, &bytes)?;
                        continue;
                    }
                    Err(error) => {
                        self.problems
                            .insert(format!("{member} — could not read the IWD copy: {error}"));
                    }
                }
            }
            self.loose(&path)?;
        }
        Ok(())
    }

    fn manifest(&self, name: &str) -> String {
        let mut text = format!("WaW FX Viewer export\nEffect: {name}\n\n");
        text.push_str("Paths are relative to the game folder. This is a copy of installed assets, not an EffectsEd source project or a standalone mod. Sound aliases are listed only. Shader cache files cover recognized preview passes.\n");
        for (title, entries) in [
            ("Copied files", self.files.values().collect::<Vec<_>>()),
            (
                "Missing files and unresolved references",
                self.problems.iter().collect(),
            ),
            ("Light elements", self.lights.iter().collect()),
            ("Sound aliases", self.sounds.iter().collect()),
        ] {
            text.push_str(&format!("\n{title} ({})\n", entries.len()));
            for entry in entries {
                text.push_str(&format!("  {entry}\n"));
            }
        }
        text
    }
}

fn quoted_directive<'a>(line: &'a str, directive: &str) -> Option<&'a str> {
    let argument = line.trim_start().strip_prefix(directive)?;
    if !argument.starts_with(char::is_whitespace) {
        return None;
    }
    argument
        .trim_start()
        .strip_prefix('"')?
        .split_once('"')
        .map(|(name, _)| name)
}

fn material_bindings(bytes: &[u8]) -> renderer::Result<(String, BTreeSet<String>)> {
    let read_offset = |offset| renderer::u32_at(bytes, offset).map(|value| value as usize);
    let family = asset_name(&renderer::string_at(bytes, read_offset(52)?)?)?;
    let count = u16::from_le_bytes(bytes.get(48..50).ok_or("Truncated material")?.try_into()?);
    let table = read_offset(56)?;
    if usize::from(count) > bytes.len().saturating_sub(table) / 12 {
        return Err("Truncated material image table".into());
    }
    let mut images = BTreeSet::new();
    for index in 0..usize::from(count) {
        let image = renderer::string_at(bytes, read_offset(table + index * 12 + 8)?)?;
        // Renderer constants such as $white are engine images, not IWI files.
        if !image.is_empty() && !image.starts_with('$') {
            images.insert(asset_name(&image)?);
        }
    }
    Ok((family, images))
}

pub(crate) fn run(game: &Path, destination: &Path, name: &str) -> Result<Report, String> {
    let game = game.canonicalize().map_err(|error| error.to_string())?;
    let destination = destination
        .canonicalize()
        .map_err(|error| error.to_string())?;
    let name = asset_name(name)?;
    let folder_name = name.rsplit('/').next().ok_or("Missing effect filename")?;
    // Stage beside the destination so a write failure cannot leave a partially
    // exported named folder, and a repeated export never merges with an old one.
    let stage = tempfile::Builder::new()
        .prefix(".waw-fx-")
        .tempdir_in(&destination)
        .map_err(|error| format!("Could not create export folder: {error}"))?;
    let mut export = Export {
        game: &game,
        output: stage.path(),
        files: BTreeMap::new(),
        problems: BTreeSet::new(),
        lights: BTreeSet::new(),
        sounds: BTreeSet::new(),
        materials: BTreeSet::new(),
        models: BTreeSet::new(),
        images: BTreeSet::new(),
        techsets: BTreeSet::new(),
        shader_cache: BTreeSet::new(),
    };
    export.effects(&name)?;
    export.models()?;
    export.materials()?;
    export.techniques()?;
    export.images()?;
    fs::write(stage.path().join("export.txt"), export.manifest(&name))
        .map_err(|error| format!("Could not write export.txt: {error}"))?;
    for number in 1..=1000 {
        let folder = if number == 1 {
            destination.join(folder_name)
        } else {
            destination.join(format!("{folder_name}-{number}"))
        };
        if folder.symlink_metadata().is_ok() {
            continue;
        }
        match fs::rename(stage.path(), &folder) {
            Ok(()) => {
                return Ok(Report {
                    folder: folder
                        .to_string_lossy()
                        .strip_prefix(r"\\?\UNC\")
                        .map(|tail| PathBuf::from(format!(r"\\{tail}")))
                        .unwrap_or_else(|| {
                            PathBuf::from(folder.to_string_lossy().trim_start_matches(r"\\?\"))
                        }),
                    files: export.files.len(),
                    warnings: export.problems.len(),
                });
            }
            Err(error)
                if error.kind() == io::ErrorKind::AlreadyExists
                    || folder.symlink_metadata().is_ok() =>
            {
                continue
            }
            Err(error) => return Err(format!("Could not finish export: {error}")),
        }
    }
    Err("Could not find a free export folder name.".into())
}
