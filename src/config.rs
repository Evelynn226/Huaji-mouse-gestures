use crate::{
    gesture::{Point, Preset, PRESETS},
    shortcut,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

const MAX_BYTES: u64 = 1024 * 1024;
const EXPORT_FORMAT: &str = "huaji-settings";
const LEGACY_SCHEMA_VERSION: u64 = 1;
const PRESET_SCHEMA_VERSION: u64 = 2;
const APP_PROFILE_SCHEMA_VERSION: u64 = 3;
const EXPORT_SCHEMA_VERSION: u64 = APP_PROFILE_SCHEMA_VERSION;
const EXPORT_DOCUMENT_FIELDS: &[&str] = &["format", "schema_version", "config"];
const PRESET_CONFIG_FIELDS: &[&str] = &["hidden_presets", "preset_names", "show_gesture_name"];
pub const MAX_CUSTOM_GESTURES: usize = 100;
pub const MAX_EXCLUDED_APPS: usize = 256;
pub const MAX_APP_PROFILES: usize = 128;
pub const MAX_GESTURE_NAME_CHARS: usize = 64;
static TEMP_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub enabled: bool,
    pub trail: Trail,
    #[serde(deserialize_with = "deserialize_unique_map")]
    pub bindings: BTreeMap<String, String>,
    pub custom: Vec<CustomGesture>,
    pub excluded: Vec<ExcludedApp>,
    #[serde(deserialize_with = "deserialize_hidden_presets")]
    pub hidden_presets: BTreeSet<String>,
    #[serde(deserialize_with = "deserialize_unique_map")]
    pub preset_names: BTreeMap<String, String>,
    pub show_gesture_name: bool,
    pub app_profiles: Vec<AppProfile>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Trail {
    pub enabled: bool,
    pub color: [u8; 3],
    pub width: f32,
    pub opacity: f32,
    pub shadow: bool,
    #[serde(default)]
    pub high_refresh: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CustomGesture {
    pub id: String,
    pub name: String,
    pub shape: Vec<Point>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcludedApp {
    pub path: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppProfile {
    pub path: PathBuf,
    /// Missing entries inherit the global binding; `None` explicitly disables it.
    #[serde(deserialize_with = "deserialize_unique_map")]
    pub bindings: BTreeMap<String, Option<String>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportDocument<F, C> {
    format: F,
    schema_version: u64,
    config: C,
}

fn deserialize_unique_map<'de, D, V>(deserializer: D) -> Result<BTreeMap<String, V>, D::Error>
where
    D: serde::Deserializer<'de>,
    V: Deserialize<'de>,
{
    struct UniqueGestureMap<V>(std::marker::PhantomData<V>);

    impl<'de, V: Deserialize<'de>> serde::de::Visitor<'de> for UniqueGestureMap<V> {
        type Value = BTreeMap<String, V>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("以手势 ID 为键的 JSON 对象")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut entries = BTreeMap::new();
            while let Some((id, value)) = map.next_entry::<String, V>()? {
                match entries.entry(id) {
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        entry.insert(value);
                    }
                    std::collections::btree_map::Entry::Occupied(entry) => {
                        return Err(serde::de::Error::custom(format!(
                            "重复的手势 ID：{}",
                            entry.key()
                        )));
                    }
                }
            }
            Ok(entries)
        }
    }

    deserializer.deserialize_map(UniqueGestureMap(std::marker::PhantomData))
}

fn deserialize_hidden_presets<'de, D>(deserializer: D) -> Result<BTreeSet<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let ids = Vec::<String>::deserialize(deserializer)?;
    let count = ids.len();
    let hidden: BTreeSet<_> = ids.into_iter().collect();
    if hidden.len() != count {
        return Err(serde::de::Error::custom("已删除的内置手势 ID 不可重复"));
    }
    Ok(hidden)
}

impl Default for Trail {
    fn default() -> Self {
        Self {
            enabled: true,
            color: [49, 89, 218],
            width: 5.0,
            opacity: 0.9,
            shadow: true,
            high_refresh: false,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            trail: Trail::default(),
            bindings: PRESETS
                .iter()
                .filter(|g| !g.default_key.is_empty())
                .map(|g| (g.id.to_owned(), g.default_key.to_owned()))
                .collect(),
            custom: Vec::new(),
            excluded: Vec::new(),
            hidden_presets: BTreeSet::new(),
            preset_names: BTreeMap::new(),
            show_gesture_name: true,
            app_profiles: Vec::new(),
        }
    }
}

pub fn validate_gesture_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("请输入手势名称".into());
    }
    if name.chars().any(char::is_control) {
        return Err("手势名称不能包含控制字符".into());
    }
    if name.chars().count() > MAX_GESTURE_NAME_CHARS {
        return Err(format!("手势名称最多 {MAX_GESTURE_NAME_CHARS} 个字符"));
    }
    Ok(())
}

impl Config {
    /// Whether this ID is a known, visible built-in gesture (not a custom gesture).
    pub fn preset_visible(&self, id: &str) -> bool {
        find_preset(id).is_some() && !self.hidden_presets.contains(id)
    }

    /// Find a profile by executable path without touching the filesystem.
    pub fn app_profile(&self, path: &Path) -> Option<&AppProfile> {
        self.app_profiles
            .iter()
            .find(|profile| same_app_path(&profile.path, path))
    }

    /// Resolve a visible gesture's shortcut for an app, falling back only when
    /// there is no app-specific entry for that gesture.
    pub fn effective_binding(&self, id: &str, app: Option<&Path>) -> Option<&str> {
        self.gesture_name(id)?;
        match app
            .and_then(|path| self.app_profile(path))
            .and_then(|profile| profile.bindings.get(id))
        {
            Some(override_key) => override_key.as_deref(),
            None => self.bindings.get(id).map(String::as_str),
        }
    }

    /// Match the same candidates for any app; an explicitly disabled gesture
    /// still matches by name, but returns no shortcut.
    pub fn match_gesture_for(
        &self,
        points: &[Point],
        app: Option<&Path>,
    ) -> Option<(&str, Option<&str>)> {
        let candidates: Vec<_> = PRESETS
            .iter()
            .filter(|preset| !self.hidden_presets.contains(preset.id))
            .map(|preset| (preset.id, preset.shape))
            .chain(
                self.custom
                    .iter()
                    .map(|g| (g.id.as_str(), g.shape.as_slice())),
            )
            .collect();
        let id = candidates[crate::gesture::recognize(points, &candidates)?].0;
        Some((self.gesture_name(id)?, self.effective_binding(id, app)))
    }

    /// Resolve the current name independently of the on-screen display preference.
    pub fn gesture_name(&self, id: &str) -> Option<&str> {
        if self.hidden_presets.contains(id) {
            return None;
        }
        if let Some(preset) = find_preset(id) {
            return Some(
                self.preset_names
                    .get(id)
                    .map_or(preset.name, String::as_str),
            );
        }
        self.custom
            .iter()
            .find(|item| item.id == id)
            .map(|item| item.name.as_str())
    }

    pub fn rename_gesture(&mut self, id: &str, name: &str) -> Result<(), String> {
        // Trim surrounding spaces without silently discarding invalid control characters.
        let name = name.trim_matches(|c: char| c.is_whitespace() && !c.is_control());
        validate_gesture_name(name)?;
        if let Some(preset) = find_preset(id) {
            if self.hidden_presets.contains(id) {
                return Err(format!("不能重命名已删除的内置手势：{id}"));
            }
            if name == preset.name {
                self.preset_names.remove(id);
            } else {
                self.preset_names.insert(id.to_owned(), name.to_owned());
            }
        } else if let Some(item) = self.custom.iter_mut().find(|item| item.id == id) {
            item.name = name.to_owned();
        } else {
            return Err(format!("未知手势：{id}"));
        }
        Ok(())
    }

    /// Remove an ID's shortcut entries (including explicit disables) in all scopes.
    pub fn remove_gesture_bindings(&mut self, id: &str) {
        self.bindings.remove(id);
        for profile in &mut self.app_profiles {
            profile.bindings.remove(id);
        }
    }

    /// Forget the built-in gesture's bindings and name override before hiding it.
    pub fn delete_preset(&mut self, id: &str) {
        if find_preset(id).is_some() {
            self.remove_gesture_bindings(id);
            self.preset_names.remove(id);
            self.hidden_presets.insert(id.to_owned());
        }
    }

    /// Restore visibility only. Deleted shortcuts are never reapplied.
    #[allow(
        dead_code,
        reason = "the UI can use restore_preset for selective restoration"
    )]
    pub fn restore_presets(&mut self) {
        self.hidden_presets.clear();
    }

    /// Restore one known preset's visibility, returning whether anything changed.
    /// The caller may check for conflicting custom shapes before restoring it.
    pub fn restore_preset(&mut self, id: &str) -> bool {
        find_preset(id).is_some() && self.hidden_presets.remove(id)
    }

    pub fn load() -> Result<Self, String> {
        Self::load_from(&config_path()?)
    }

    fn load_from(path: &Path) -> Result<Self, String> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(format!("无法读取 {}：{e}", path.display())),
        };
        let bytes = read_limited(file, path)?;
        let document: Value = decode_json(&bytes)?;
        let root = document.as_object().ok_or("配置必须是 JSON 对象")?;
        if has_any_field(root, EXPORT_DOCUMENT_FIELDS) {
            return Err("请通过导入功能应用备份，而不是直接替换活动配置文件".into());
        }
        let version = unwrapped_schema_version(root);
        if version != LEGACY_SCHEMA_VERSION {
            // The oldest local files retain their historical defaulting behavior.
            // Later writers always emitted complete files, including bindings.
            check_config_shape(&document, version)?;
        }
        let cfg: Self = decode_json(&bytes)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Read and validate a migration file without writing or applying anything.
    pub fn import(path: &Path) -> Result<Self, String> {
        let path = file_path(path)?;
        let read_error = |e| format!("无法读取 {}：{e}", path.display());
        if !fs::metadata(&path).map_err(read_error)?.is_file() {
            return Err("请选择普通的配置文件".into());
        }
        let bytes = read_limited(File::open(&path).map_err(read_error)?, &path)?;
        // Check object shapes separately: serde's struct defaults allow missing fields
        // locally, and derived struct deserializers can also accept positional arrays.
        // Decode the original bytes again so duplicate fields are not hidden by Value.
        let document: Value = decode_json(&bytes)?;
        let root = document.as_object().ok_or("配置必须是 JSON 对象")?;
        let cfg: Self = if has_any_field(root, EXPORT_DOCUMENT_FIELDS) {
            if root.get("format").and_then(Value::as_str) != Some(EXPORT_FORMAT) {
                return Err("无法识别划迹配置文件标识".into());
            }
            let version = root
                .get("schema_version")
                .and_then(Value::as_u64)
                .ok_or("缺少有效的划迹配置文件版本")?;
            if !matches!(
                version,
                LEGACY_SCHEMA_VERSION | PRESET_SCHEMA_VERSION | APP_PROFILE_SCHEMA_VERSION
            ) {
                return Err(format!("不支持划迹配置文件版本 {version}"));
            }
            let payload = root.get("config").ok_or("缺少划迹配置内容")?;
            check_config_shape(payload, version)?;
            decode_json::<ExportDocument<String, Self>>(&bytes)?.config
        } else {
            // Importing a partial file would replace omitted settings with defaults.
            check_config_shape(&document, unwrapped_schema_version(root))?;
            decode_json(&bytes)?
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Write a portable migration file, never replacing the live settings file.
    pub fn export(&self, path: &Path) -> Result<(), String> {
        self.export_to(path, &config_path()?)
    }

    fn export_to(&self, path: &Path, active: &Path) -> Result<(), String> {
        let path = file_path(path)?;
        let active = file_path(active)?;
        let resolve_error = |e| format!("无法检查导出路径：{e}");
        let target = resolve_path(&path).map_err(resolve_error)?;
        let settings = resolve_path(&active).map_err(resolve_error)?;
        if same_path(&target, &settings) {
            return Err("不能将导出文件保存为当前活动配置 settings.json，请选择其他位置".into());
        }
        self.validate()?;
        write_atomic(
            &path,
            &ExportDocument {
                format: EXPORT_FORMAT,
                schema_version: EXPORT_SCHEMA_VERSION,
                config: self,
            },
        )
    }

    pub fn save(&self) -> Result<(), String> {
        self.save_to(&config_path()?)
    }

    fn save_to(&self, path: &Path) -> Result<(), String> {
        self.validate()?;
        write_atomic(path, self)
    }

    fn validate(&self) -> Result<(), String> {
        if !(2.0..=20.0).contains(&self.trail.width) || !(0.0..=1.0).contains(&self.trail.opacity) {
            return Err("轨迹线宽或不透明度超出范围".into());
        }
        if self.custom.len() > MAX_CUSTOM_GESTURES || self.excluded.len() > MAX_EXCLUDED_APPS {
            return Err(format!(
                "自定义手势最多 {MAX_CUSTOM_GESTURES} 个，排除应用最多 {MAX_EXCLUDED_APPS} 个"
            ));
        }
        if self.app_profiles.len() > MAX_APP_PROFILES {
            return Err(format!("应用专用配置最多 {MAX_APP_PROFILES} 个"));
        }
        for id in &self.hidden_presets {
            if find_preset(id).is_none() {
                return Err(format!("未知的已删除内置手势：{id}"));
            }
            if self.bindings.contains_key(id) {
                return Err(format!("已删除的内置手势不能保留快捷键绑定：{id}"));
            }
        }
        for (id, name) in &self.preset_names {
            if !self.preset_visible(id) {
                return Err(format!("不能为未知或已删除的内置手势设置名称：{id}"));
            }
            validate_gesture_name(name).map_err(|e| format!("手势 {id}：{e}"))?;
        }
        let mut ids: HashSet<&str> = PRESETS.iter().map(|x| x.id).collect();
        for entry in &self.custom {
            if entry.id.is_empty()
                || entry.id.len() > 120
                || !ids.insert(&entry.id)
                || !(2..=512).contains(&entry.shape.len())
                || entry
                    .shape
                    .iter()
                    .any(|p| !p.x.is_finite() || !p.y.is_finite())
            {
                return Err("存在无效或重复的自定义手势".into());
            }
            validate_gesture_name(&entry.name).map_err(|e| format!("手势 {}：{e}", entry.id))?;
        }
        for (id, key) in &self.bindings {
            if !ids.contains(id.as_str()) {
                return Err(format!("未知手势：{id}"));
            }
            shortcut::parse(key).map_err(|e| format!("快捷键 {id}：{e}"))?;
        }
        // The listed applications may not exist here; never resolve or open them.
        for entry in &self.excluded {
            if !entry.path.is_absolute() {
                return Err("排除应用需使用完整路径".into());
            }
            if entry.path.as_os_str().as_encoded_bytes().contains(&0) {
                return Err("排除应用路径包含无效字符".into());
            }
        }
        for (index, profile) in self.app_profiles.iter().enumerate() {
            let path = &profile.path;
            if !path.is_absolute() {
                return Err("应用专用配置需使用完整路径".into());
            }
            if !is_app_file_path(path) {
                return Err(format!("无效的应用路径：{}", path.display()));
            }
            if self.app_profiles[..index]
                .iter()
                .any(|other| same_app_path(&other.path, path))
            {
                return Err(format!("重复的应用路径：{}", path.display()));
            }
            for (id, key) in &profile.bindings {
                if !ids.contains(id.as_str()) || self.hidden_presets.contains(id) {
                    return Err(format!("应用专用配置包含未知或已删除的手势：{id}"));
                }
                if let Some(key) = key {
                    shortcut::parse(key).map_err(|e| format!("应用专用快捷键 {id}：{e}"))?;
                }
            }
        }
        Ok(())
    }
}

fn find_preset(id: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|preset| preset.id == id)
}

fn decode_json<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, String> {
    serde_json::from_slice(bytes).map_err(|e| format!("配置格式无效：{e}"))
}

fn has_any_field(object: &serde_json::Map<String, Value>, fields: &[&str]) -> bool {
    fields.iter().any(|key| object.contains_key(*key))
}

fn unwrapped_schema_version(root: &serde_json::Map<String, Value>) -> u64 {
    if root.contains_key("app_profiles") {
        APP_PROFILE_SCHEMA_VERSION
    } else if has_any_field(root, PRESET_CONFIG_FIELDS) {
        PRESET_SCHEMA_VERSION
    } else {
        LEGACY_SCHEMA_VERSION
    }
}

fn check_config_shape(value: &Value, version: u64) -> Result<(), String> {
    let mut fields = vec!["enabled", "trail", "bindings", "custom", "excluded"];
    if version >= PRESET_SCHEMA_VERSION {
        fields.extend_from_slice(PRESET_CONFIG_FIELDS);
    }
    if version >= APP_PROFILE_SCHEMA_VERSION {
        fields.push("app_profiles");
    }
    let config = check_object(value, "配置", &fields)?;
    // Backups and active files written before high_refresh omit it in all schemas.
    check_object_with_optional(
        &config["trail"],
        "轨迹设置",
        &["enabled", "color", "width", "opacity", "shadow"],
        &["high_refresh"],
    )?;
    for gesture in config["custom"].as_array().ok_or("自定义手势必须是数组")? {
        let gesture = check_object(gesture, "自定义手势", &["id", "name", "shape"])?;
        for point in gesture["shape"].as_array().ok_or("手势轨迹必须是数组")? {
            check_object(point, "轨迹坐标", &["x", "y"])?;
        }
    }
    for app in config["excluded"].as_array().ok_or("排除应用必须是数组")? {
        check_object(app, "排除应用", &["path"])?;
    }
    if version >= APP_PROFILE_SCHEMA_VERSION {
        for profile in config["app_profiles"]
            .as_array()
            .ok_or("应用专用配置必须是数组")?
        {
            check_object(profile, "应用专用配置", &["path", "bindings"])?;
        }
    }
    Ok(())
}

fn check_object<'a>(
    value: &'a Value,
    label: &str,
    fields: &[&str],
) -> Result<&'a serde_json::Map<String, Value>, String> {
    check_object_with_optional(value, label, fields, &[])
}

fn check_object_with_optional<'a>(
    value: &'a Value,
    label: &str,
    required: &[&str],
    optional: &[&str],
) -> Result<&'a serde_json::Map<String, Value>, String> {
    let object = value
        .as_object()
        .ok_or_else(|| format!("{label}必须是 JSON 对象"))?;
    if let Some(unknown) = object
        .keys()
        .map(String::as_str)
        .find(|key| !required.contains(key) && !optional.contains(key))
    {
        return Err(format!("{label}包含未知字段：{unknown}"));
    }
    if let Some(missing) = required.iter().find(|field| !object.contains_key(**field)) {
        return Err(format!("{label}缺少必要字段：{missing}"));
    }
    Ok(object)
}

fn read_limited(file: File, path: &Path) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("无法读取 {}：{e}", path.display()))?;
    check_size(&bytes)?;
    Ok(bytes)
}

fn check_size(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() as u64 > MAX_BYTES {
        return Err("配置文件超过 1 MiB".into());
    }
    Ok(())
}

fn write_atomic(path: &Path, value: &impl Serialize) -> Result<(), String> {
    let data = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    check_size(&data)?;
    let parent = path.parent().ok_or("找不到配置目录")?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let create_temp = || {
        for _ in 0..32 {
            let suffix = TEMP_ID.fetch_add(1, Ordering::Relaxed);
            let temp = parent.join(format!(".settings.{}.{suffix}.tmp", std::process::id()));
            // The export filename is user-selected; never write directly to it.
            if same_path(&temp, path) {
                continue;
            }
            match OpenOptions::new().write(true).create_new(true).open(&temp) {
                Ok(file) => return Ok((temp, file)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("无法建立配置临时文件：{e}")),
            }
        }
        Err("无法分配配置临时文件名".into())
    };
    let (temp, mut file) = create_temp()?;
    let result = (|| {
        file.write_all(&data)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.map_err(|e| format!("无法保存 {}：{e}", path.display()))
}

fn file_path(path: &Path) -> Result<PathBuf, String> {
    let path = std::path::absolute(path).map_err(|e| format!("无效的配置文件路径：{e}"))?;
    if path.file_name().is_none() || path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err("无效的配置文件路径".into());
    }
    if !is_regular_win32_path(&path) {
        return Err("配置文件不能使用设备路径或备用数据流".into());
    }
    Ok(path)
}

// Profiles can be migrated even when the executable does not exist on this machine.
fn is_app_file_path(path: &Path) -> bool {
    if path.file_name().is_none()
        || path.to_str().is_none_or(|path| path.contains('\0'))
        || !is_regular_win32_path(path)
    {
        return false;
    }
    #[cfg(windows)]
    {
        use std::path::Component;
        if path.components().any(|part| {
            matches!(part, Component::Normal(name) if name.as_encoded_bytes().iter().any(|&b| {
                b < b' ' || matches!(b, b'<' | b'>' | b'"' | b'|' | b'?' | b'*')
            }))
        }) {
            return false;
        }
    }
    true
}

#[cfg(windows)]
fn is_regular_win32_path(path: &Path) -> bool {
    use std::path::{Component, Prefix};

    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return false;
    };
    matches!(
        prefix.kind(),
        Prefix::Disk(_) | Prefix::VerbatimDisk(_) | Prefix::UNC(_, _) | Prefix::VerbatimUNC(_, _)
    ) && !parts.any(
        |part| matches!(part, Component::Normal(name) if name.as_encoded_bytes().contains(&b':')),
    )
}

#[cfg(not(windows))]
fn is_regular_win32_path(_: &Path) -> bool {
    true
}

// Resolve symlinks/junctions and alternate spellings even if the file (or its
// parent directory) does not exist yet. Do not create directories to check it.
fn resolve_path(path: &Path) -> io::Result<PathBuf> {
    let mut base = path;
    let mut suffix = Vec::new();
    loop {
        match fs::canonicalize(base) {
            Ok(mut resolved) => {
                resolved.extend(suffix.into_iter().rev());
                return Ok(resolved);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                match fs::symlink_metadata(base) {
                    // Don't assume a dangling symlink/junction is a missing file.
                    Ok(_) => return Err(e),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
                match (base.file_name(), base.parent()) {
                    (Some(name), Some(parent)) => {
                        suffix.push(name);
                        base = parent;
                    }
                    _ => return Err(e),
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// Compare executable paths using Win32 ordinal case-insensitive matching on Windows.
/// Does not resolve filesystem aliases or require either path to exist.
pub fn same_app_path(a: &Path, b: &Path) -> bool {
    same_path(a, b)
}

#[cfg(windows)]
fn same_path(a: &Path, b: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Globalization::{CompareStringOrdinal, CSTR_EQUAL};

    let a: Vec<_> = a.as_os_str().encode_wide().collect();
    let b: Vec<_> = b.as_os_str().encode_wide().collect();
    // SAFETY: Both pointers refer to readable buffers of the stated lengths.
    unsafe {
        CompareStringOrdinal(a.as_ptr(), a.len() as i32, b.as_ptr(), b.len() as i32, 1)
            == CSTR_EQUAL
    }
}

#[cfg(not(windows))]
fn same_path(a: &Path, b: &Path) -> bool {
    a == b
}

fn config_path() -> Result<PathBuf, String> {
    std::env::var_os("LOCALAPPDATA")
        .map(|dir| PathBuf::from(dir).join("Huaji").join("settings.json"))
        .ok_or_else(|| "系统未提供 LOCALAPPDATA".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "huaji-config-test-{}-{}",
                std::process::id(),
                TEMP_ID.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn settings_round_trip_and_replace() {
        let dir = TempDir::new();
        let path = dir.path("settings.json");
        let mut cfg = Config::default();
        assert_eq!(Config::load_from(&path).unwrap(), cfg);
        cfg.save_to(&path).unwrap();
        cfg.enabled = false;
        cfg.delete_preset("left");
        cfg.rename_gesture("right", "前进").unwrap();
        cfg.show_gesture_name = false;
        cfg.trail.width = 11.0;
        cfg.save_to(&path).unwrap();
        assert_eq!(Config::load_from(&path).unwrap(), cfg);
        assert_eq!(Config::import(&path).unwrap(), cfg);
        cfg.trail.opacity = 2.0;
        assert!(cfg.save_to(&path).is_err());
        assert!(!Config::load_from(&path).unwrap().enabled);
    }

    fn custom_gesture(id: &str, name: &str) -> CustomGesture {
        CustomGesture {
            id: id.into(),
            name: name.into(),
            shape: vec![Point::new(0.0, 0.0), Point::new(1.0, 1.0)],
        }
    }

    #[test]
    fn deleting_and_restoring_presets_does_not_reapply_bindings_or_overrides() {
        let mut cfg = Config::default();
        assert!(cfg.show_gesture_name);
        assert!(cfg.preset_visible("left"));
        assert_eq!(
            cfg.bindings.get("left").map(String::as_str),
            Some("Alt+Left")
        );
        cfg.rename_gesture("left", "返回").unwrap();
        cfg.rename_gesture("right", "前进").unwrap();
        cfg.bindings.insert("close".into(), "Alt+F4".into());
        cfg.custom.push(custom_gesture("custom-1", "自定义轨迹"));
        cfg.bindings.insert("custom-1".into(), "Ctrl+T".into());

        for id in ["left", "left", "close", "custom-1", "unknown"] {
            cfg.delete_preset(id);
        }
        assert!(!cfg.preset_visible("left"));
        assert!(!cfg.preset_visible("custom-1"));
        assert!(!cfg.preset_visible("unknown"));
        assert_eq!(
            cfg.hidden_presets,
            BTreeSet::from(["close".into(), "left".into()])
        );
        assert_eq!(cfg.gesture_name("left"), None);
        assert!(!cfg.preset_names.contains_key("left"));
        assert!(!cfg.bindings.contains_key("left"));
        assert!(!cfg.bindings.contains_key("close"));
        assert!(cfg.bindings.contains_key("custom-1"));
        assert!(cfg.rename_gesture("left", "返回").is_err());
        assert!(cfg.validate().is_ok());

        assert!(!cfg.restore_preset("unknown"));
        assert!(cfg.restore_preset("left"));
        assert!(!cfg.restore_preset("left"));
        assert!(cfg.preset_visible("left"));
        assert!(!cfg.preset_visible("close"));
        let saved_bindings = cfg.bindings.clone();
        let saved_names = cfg.preset_names.clone();
        cfg.restore_presets();
        assert!(cfg.preset_visible("close"));
        assert_eq!(cfg.gesture_name("left"), Some("左"));
        assert_eq!(cfg.bindings, saved_bindings);
        assert_eq!(cfg.preset_names, saved_names);
        assert_eq!(cfg.gesture_name("right"), Some("前进"));
    }

    #[test]
    fn app_binding_inherits_overrides_or_disables_without_changing_recognition() {
        let dir = TempDir::new();
        let app = dir.path("编辑器.exe");
        let other = dir.path("浏览器.exe");
        let mut cfg = Config::default();
        cfg.app_profiles.push(AppProfile {
            path: app.clone(),
            bindings: BTreeMap::new(),
        });
        let stroke = find_preset("left").unwrap().shape;
        assert_eq!(cfg.app_profile(&app), cfg.app_profiles.first());
        assert_eq!(cfg.app_profile(&other), None);
        assert_eq!(cfg.effective_binding("left", Some(&app)), Some("Alt+Left"));
        assert_eq!(
            cfg.match_gesture_for(stroke, Some(&app)),
            cfg.match_gesture_for(stroke, None)
        );

        cfg.app_profiles[0]
            .bindings
            .insert("left".into(), Some("Ctrl+Z".into()));
        assert_eq!(cfg.effective_binding("left", Some(&app)), Some("Ctrl+Z"));
        assert_eq!(
            cfg.match_gesture_for(stroke, Some(&app)),
            Some(("左", Some("Ctrl+Z")))
        );
        assert_eq!(
            cfg.match_gesture_for(stroke, Some(&other)),
            Some(("左", Some("Alt+Left")))
        );

        cfg.app_profiles[0].bindings.insert("left".into(), None);
        assert_eq!(cfg.effective_binding("left", Some(&app)), None);
        assert_eq!(
            cfg.match_gesture_for(stroke, Some(&app)),
            Some(("左", None))
        );
        assert_eq!(
            cfg.match_gesture_for(stroke, None),
            Some(("左", Some("Alt+Left")))
        );
        assert_eq!(cfg.effective_binding("down", Some(&app)), None);

        // A profile may enable a gesture that is unbound globally.
        cfg.app_profiles[0]
            .bindings
            .insert("down".into(), Some("Ctrl+S".into()));
        assert_eq!(cfg.effective_binding("down", Some(&app)), Some("Ctrl+S"));
        assert_eq!(cfg.effective_binding("down", None), None);
    }

    #[test]
    fn removing_gesture_bindings_cleans_global_and_all_app_profiles() {
        let dir = TempDir::new();
        let mut cfg = Config::default();
        cfg.custom.push(custom_gesture("custom-1", "自定义轨迹"));
        cfg.bindings.insert("custom-1".into(), "Ctrl+T".into());
        cfg.app_profiles = vec![
            AppProfile {
                path: dir.path("a.exe"),
                bindings: BTreeMap::from([
                    ("left".into(), None),
                    ("custom-1".into(), Some("Ctrl+W".into())),
                    ("right".into(), Some("Ctrl+R".into())),
                ]),
            },
            AppProfile {
                path: dir.path("b.exe"),
                bindings: BTreeMap::from([
                    ("left".into(), Some("Ctrl+Z".into())),
                    ("custom-1".into(), None),
                ]),
            },
        ];
        assert!(cfg.validate().is_ok());
        cfg.delete_preset("left");
        assert!(!cfg.preset_visible("left"));
        assert!(cfg.restore_preset("left"));
        cfg.remove_gesture_bindings("custom-1");
        assert_eq!(cfg.custom.len(), 1); // The caller still owns the gesture list.
        cfg.custom.clear();
        for id in ["left", "custom-1"] {
            assert!(!cfg.bindings.contains_key(id));
            assert!(cfg
                .app_profiles
                .iter()
                .all(|p| !p.bindings.contains_key(id)));
        }
        assert_eq!(
            cfg.effective_binding("right", Some(&dir.path("a.exe"))),
            Some("Ctrl+R")
        );
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn app_paths_must_be_unique_using_lookup_comparison() {
        let dir = TempDir::new();
        let path = dir.path("NotePad.exe");
        let alternate = dir.path("notepad.EXE");
        let mut cfg = Config {
            app_profiles: vec![AppProfile {
                path: path.clone(),
                bindings: BTreeMap::new(),
            }],
            ..Config::default()
        };
        assert!(same_app_path(&path, &path));
        assert_eq!(same_app_path(&path, &alternate), cfg!(windows));
        assert_eq!(cfg.app_profile(&alternate).is_some(), cfg!(windows));
        assert!(cfg.validate().is_ok());

        cfg.app_profiles.push(AppProfile {
            path: alternate,
            bindings: BTreeMap::new(),
        });
        assert_eq!(cfg.validate().is_err(), cfg!(windows));
        cfg.app_profiles[1].path = path;
        assert!(cfg.validate().unwrap_err().contains("重复"));
    }

    #[test]
    fn renames_visible_presets_and_custom_gestures_without_requiring_unique_names() {
        let mut cfg = Config::default();
        cfg.custom.push(custom_gesture("custom-1", "自定义轨迹"));
        for id in ["left", "right", "custom-1"] {
            cfg.rename_gesture(id, "  浏览器返回　").unwrap();
            assert_eq!(cfg.gesture_name(id), Some("浏览器返回"));
        }
        cfg.show_gesture_name = false;
        assert_eq!(cfg.gesture_name("left"), Some("浏览器返回"));
        assert_eq!(cfg.gesture_name("unknown"), None);
        assert!(!cfg.preset_names.contains_key("custom-1"));
        assert!(cfg.validate().is_ok());
        assert!(cfg.rename_gesture("unknown", "有效名称").is_err());
        cfg.rename_gesture("left", " 左 ").unwrap();
        assert!(!cfg.preset_names.contains_key("left"));
        assert_eq!(cfg.gesture_name("left"), Some("左"));

        let limit = "划".repeat(MAX_GESTURE_NAME_CHARS);
        assert!(validate_gesture_name(&limit).is_ok());
        cfg.rename_gesture("custom-1", &format!(" {limit} "))
            .unwrap();
        assert_eq!(cfg.gesture_name("custom-1"), Some(limit.as_str()));
        let previous = cfg.clone();
        let too_long = format!("{limit}迹");
        for name in [
            "",
            " 　",
            "a\0b",
            "a\u{0085}b",
            "\t有效名称",
            "有效名称\n",
            &too_long,
        ] {
            assert!(validate_gesture_name(name).is_err(), "{name:?}");
            assert!(cfg.rename_gesture("custom-1", name).is_err(), "{name:?}");
            assert_eq!(cfg, previous);
        }
    }

    #[test]
    fn migration_round_trip_with_unicode_and_empty_bindings() {
        let dir = TempDir::new();
        let active = dir.path("settings.json");
        let backup = dir.path("划迹-迁移.json");
        let mut cfg = Config {
            enabled: false,
            bindings: BTreeMap::new(),
            custom: vec![custom_gesture("custom-1", "自定义轨迹")],
            excluded: vec![ExcludedApp {
                path: dir.path("排除应用.exe"),
            }],
            ..Config::default()
        };
        cfg.trail.shadow = false;
        cfg.trail.high_refresh = true;
        cfg.delete_preset("left");
        cfg.rename_gesture("right", "前进→").unwrap();
        cfg.show_gesture_name = false;
        cfg.app_profiles.push(AppProfile {
            path: dir.path("应用.exe"),
            bindings: BTreeMap::from([
                ("right".into(), None),
                ("custom-1".into(), Some("Ctrl+T".into())),
            ]),
        });
        cfg.export_to(&backup, &active).unwrap();
        let doc: Value = decode_json(&fs::read(&backup).unwrap()).unwrap();
        assert_eq!(doc["format"], EXPORT_FORMAT);
        assert_eq!(doc["schema_version"], 3);
        assert_eq!(doc["config"]["trail"]["high_refresh"], true);
        assert_eq!(doc["config"]["hidden_presets"], serde_json::json!(["left"]));
        assert_eq!(doc["config"]["preset_names"]["right"], "前进→");
        assert_eq!(doc["config"]["show_gesture_name"], false);
        assert!(doc["config"]["bindings"].as_object().unwrap().is_empty());
        assert_eq!(
            doc["config"]["app_profiles"][0]["bindings"],
            serde_json::json!({"right": null, "custom-1": "Ctrl+T"})
        );
        assert_eq!(Config::import(&backup).unwrap(), cfg);
        assert!(!active.exists());
        cfg.save_to(&active).unwrap();
        assert_eq!(Config::load_from(&active).unwrap(), cfg);
        assert_eq!(Config::import(&active).unwrap(), cfg);
    }

    #[test]
    fn old_schema_three_defaults_to_standard_refresh() {
        let dir = TempDir::new();
        let active = dir.path("settings.json");
        let backup = dir.path("schema-3.json");
        assert!(!Trail::default().high_refresh);
        let mut config = serde_json::to_value(Config::default()).unwrap();
        config["trail"]
            .as_object_mut()
            .unwrap()
            .remove("high_refresh")
            .unwrap();
        fs::write(&active, config.to_string()).unwrap();
        fs::write(
            &backup,
            serde_json::json!({
                "format": EXPORT_FORMAT,
                "schema_version": 3,
                "config": config,
            })
            .to_string(),
        )
        .unwrap();
        assert!(!Config::load_from(&active).unwrap().trail.high_refresh);
        assert!(!Config::import(&active).unwrap().trail.high_refresh);
        assert!(!Config::import(&backup).unwrap().trail.high_refresh);
    }

    #[test]
    fn migrates_legacy_unwrapped_settings_and_schema_one_backups() {
        let dir = TempDir::new();
        let legacy = dir.path("settings.json");
        let backup = dir.path("schema-1.json");
        let cfg = Config {
            enabled: false,
            bindings: BTreeMap::new(),
            custom: vec![custom_gesture("custom-1", " 旧自定义手势 ")],
            ..Config::default()
        };
        let mut old = serde_json::to_value(&cfg).unwrap();
        for key in PRESET_CONFIG_FIELDS.iter().copied().chain(["app_profiles"]) {
            old.as_object_mut().unwrap().remove(key).unwrap();
        }
        old["trail"].as_object_mut().unwrap().remove("high_refresh");
        fs::write(&legacy, old.to_string()).unwrap();
        fs::write(
            &backup,
            serde_json::json!({
                "format": EXPORT_FORMAT,
                "schema_version": 1,
                "config": old,
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(Config::import(&legacy).unwrap(), cfg);
        assert_eq!(Config::load_from(&legacy).unwrap(), cfg);
        assert_eq!(Config::import(&backup).unwrap(), cfg);
        assert!(Config::load_from(&backup).is_err());

        fs::write(&legacy, r#"{"bindings":{}}"#).unwrap();
        assert!(Config::import(&legacy).is_err());
        let local = Config::load_from(&legacy).unwrap();
        assert!(local.bindings.is_empty());
        assert_eq!(local.trail, Trail::default());
    }

    #[test]
    fn rejects_malformed_unrecognized_or_partially_damaged_imports() {
        let dir = TempDir::new();
        let active = dir.path("settings.json");
        let incoming = dir.path("配置.json");
        Config::default().save_to(&active).unwrap();
        let original = fs::read(&active).unwrap();
        let rejects = |bad: &str| {
            fs::write(&incoming, bad).unwrap();
            assert!(Config::import(&incoming).is_err(), "{bad}");
            assert_eq!(fs::read(&active).unwrap(), original, "{bad}");
        };
        for bad in [
            "{}",
            "[]",
            "[false]",
            r#"{"unrelated":false}"#,
            r#"{"enabled":true}"#,
            r#"{"enabled":false,"custom":["#,
            r#"{"format":"other-product","schema_version":1,"config":{}}"#,
            r#"{"format":"huaji-settings","schema_version":1,"config":{"enabled":false}}"#,
        ] {
            rejects(bad);
        }
        let valid: Value = decode_json(&original).unwrap();
        for (field, bad) in [
            ("trail", "{}"),
            ("trail", "[true,[49,89,218],5,0.9,true]"),
            (
                "trail",
                r#"{"enabled":true,"color":[49,89,218],"width":1,"opacity":0.9,"shadow":true}"#,
            ),
            (
                "trail",
                r#"{"enabled":true,"color":[49,89,218],"width":5,"opacity":0.9,"shadow":true,"extra":true}"#,
            ),
            ("bindings", "[]"),
            ("bindings", "null"),
            ("bindings", r#"{"left":"invalid"}"#),
            ("bindings", r#"{"unknown":"Alt+Left"}"#),
            (
                "custom",
                r#"[{"id":"custom-1","name":"测试","shape":[[0,0],[1,1]]}]"#,
            ),
            (
                "custom",
                r#"[{"id":"custom-1","name":"测试","shape":[{"x":0,"y":0},{"x":1,"y":1,"z":2}]}]"#,
            ),
            ("excluded", r#"[{"path":"relative.exe"}]"#),
            ("typo", "[]"),
        ] {
            let mut doc = valid.clone();
            doc[field] = serde_json::from_str(bad).unwrap();
            rejects(&doc.to_string());
        }
        for required in ["enabled", "color", "width", "opacity", "shadow"] {
            let mut missing = valid.clone();
            missing["trail"].as_object_mut().unwrap().remove(required);
            rejects(&missing.to_string());
        }
        let mut invalid = valid.clone();
        invalid["trail"]["high_refresh"] = serde_json::json!("true");
        rejects(&invalid.to_string());

        let mut nul_path = dir.path("排除应用.exe").into_os_string();
        nul_path.push("\0extra");
        let mut doc = valid.clone();
        doc["excluded"] = serde_json::json!([{ "path": PathBuf::from(nul_path) }]);
        rejects(&doc.to_string());

        let valid_json = valid.to_string();
        rejects(&format!(r#"{{"enabled":false,{}"#, &valid_json[1..]));
        rejects(&valid_json.replacen("\"bindings\":{", r#""bindings":{"left":"Alt+Right","#, 1));
        assert!(Config::import(&dir.0).is_err());
        assert!(Config::import(&dir.path("missing.json")).is_err());
    }

    #[test]
    fn migrates_schema_two_and_its_unwrapped_settings() {
        let dir = TempDir::new();
        let legacy = dir.path("settings.json");
        let backup = dir.path("schema-2.json");
        let mut cfg = Config::default();
        cfg.delete_preset("left");
        cfg.rename_gesture("right", "前进").unwrap();
        cfg.show_gesture_name = false;
        let mut old = serde_json::to_value(&cfg).unwrap();
        old.as_object_mut().unwrap().remove("app_profiles").unwrap();
        old["trail"].as_object_mut().unwrap().remove("high_refresh");
        fs::write(&legacy, old.to_string()).unwrap();
        fs::write(
            &backup,
            serde_json::json!({
                "format": EXPORT_FORMAT,
                "schema_version": 2,
                "config": old,
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(Config::load_from(&legacy).unwrap(), cfg);
        assert_eq!(Config::import(&legacy).unwrap(), cfg);
        assert_eq!(Config::import(&backup).unwrap(), cfg);
    }

    #[test]
    fn rejects_incomplete_configs_and_mixed_backup_schemas() {
        let dir = TempDir::new();
        let path = dir.path("backup.json");
        let mut cfg = Config::default();
        cfg.delete_preset("left");
        let config3 = serde_json::to_value(&cfg).unwrap();
        let mut config2 = config3.clone();
        config2
            .as_object_mut()
            .unwrap()
            .remove("app_profiles")
            .unwrap();
        let rejects_wrapped = |version, config: &Value| {
            let wrapped = serde_json::json!({
                "format": EXPORT_FORMAT,
                "schema_version": version,
                "config": config,
            });
            fs::write(&path, wrapped.to_string()).unwrap();
            assert!(Config::import(&path).is_err(), "{wrapped}");
        };
        for (version, config) in [(2, &config2), (3, &config3)] {
            for key in PRESET_CONFIG_FIELDS.iter().copied().chain(["bindings"]) {
                let mut partial = config.clone();
                partial.as_object_mut().unwrap().remove(key).unwrap();
                fs::write(&path, partial.to_string()).unwrap();
                assert!(
                    Config::import(&path).is_err(),
                    "schema {version}, missing {key}"
                );
                assert!(
                    Config::load_from(&path).is_err(),
                    "schema {version}, missing {key}"
                );
                rejects_wrapped(version, &partial);
            }
        }
        rejects_wrapped(1, &config2);
        rejects_wrapped(2, &config3);
        rejects_wrapped(3, &config2);
        let mut mixed = config3;
        for key in PRESET_CONFIG_FIELDS {
            mixed.as_object_mut().unwrap().remove(*key).unwrap();
        }
        rejects_wrapped(1, &mixed);
        fs::write(&path, mixed.to_string()).unwrap();
        assert!(Config::import(&path).is_err());
        assert!(Config::load_from(&path).is_err());
    }

    #[test]
    fn rejects_invalid_preset_configuration_without_replacing_saved_files() {
        let dir = TempDir::new();
        let incoming = dir.path("incoming.json");
        let active = dir.path("settings.json");
        let backup = dir.path("backup.json");
        let mut cfg = Config::default();
        cfg.custom.push(custom_gesture("custom-1", "自定义手势"));
        cfg.save_to(&active).unwrap();
        cfg.export_to(&backup, &active).unwrap();
        let original = fs::read(&active).unwrap();
        let exported = fs::read(&backup).unwrap();
        let mut envelope: Value = decode_json(&exported).unwrap();
        let valid: Value = decode_json(&original).unwrap();
        for (field, bad) in [
            ("hidden_presets", r#"["unknown"]"#),
            ("hidden_presets", r#"["custom-1"]"#),
            ("hidden_presets", r#"["left"]"#), // conflicts with an active binding
            ("hidden_presets", r#"["down","down"]"#),
            ("hidden_presets", "{}"),
            ("preset_names", r#"{"unknown":"名称"}"#),
            ("preset_names", r#"{"custom-1":"名称"}"#),
            ("preset_names", r#"{"left":"\u0000名称"}"#),
            ("preset_names", r#"{"left":"　"}"#),
            ("preset_names", "[]"),
            ("show_gesture_name", "null"),
            ("show_gesture_name", "0"),
            (
                "custom",
                r#"[{"id":"custom-1","name":"坏\n名称","shape":[{"x":0,"y":0},{"x":1,"y":1}]}]"#,
            ),
        ] {
            envelope["config"] = valid.clone();
            envelope["config"][field] = serde_json::from_str(bad).unwrap();
            fs::write(&incoming, envelope.to_string()).unwrap();
            assert!(Config::import(&incoming).is_err(), "{field}: {bad}");
        }
        let duplicate_names = valid.to_string().replace(
            r#""preset_names":{}"#,
            r#""preset_names":{"left":"第一名称","left":"第二名称"}"#,
        );
        fs::write(&incoming, duplicate_names).unwrap();
        assert!(Config::import(&incoming).is_err());

        cfg.delete_preset("down");
        cfg.preset_names.insert("down".into(), "残留名称".into());
        fs::write(&incoming, serde_json::to_vec(&cfg).unwrap()).unwrap();
        assert!(Config::import(&incoming).is_err());
        assert!(Config::load_from(&incoming).is_err());
        assert!(cfg.save_to(&active).is_err());
        assert!(cfg.export_to(&backup, &active).is_err());
        assert_eq!(fs::read(&active).unwrap(), original);
        assert_eq!(fs::read(&backup).unwrap(), exported);
    }

    #[test]
    fn unknown_schema_version_is_rejected_without_fallback() {
        let dir = TempDir::new();
        let path = dir.path("future.json");
        let mut doc = serde_json::json!({
            "format": EXPORT_FORMAT,
            "schema_version": EXPORT_SCHEMA_VERSION + 1,
            "config": Config::default()
        });
        fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        assert!(Config::import(&path).unwrap_err().contains("不支持"));
        doc["schema_version"] = serde_json::json!(EXPORT_SCHEMA_VERSION);
        doc["extra"] = serde_json::json!(true);
        fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        assert!(Config::import(&path).unwrap_err().contains("unknown field"));
    }

    #[test]
    fn enforces_size_on_read_and_write_without_overwriting_files() {
        let dir = TempDir::new();
        let active = dir.path("settings.json");
        let path = dir.path("backup.json");
        let cfg = Config {
            enabled: false,
            ..Config::default()
        };
        let mut bytes = serde_json::to_vec(&cfg).unwrap();
        bytes.resize(MAX_BYTES as usize, b' ');
        fs::write(&path, &bytes).unwrap();
        assert!(!Config::import(&path).unwrap().enabled);
        bytes.push(b' ');
        fs::write(&path, &bytes).unwrap();
        assert!(Config::import(&path).unwrap_err().contains("1 MiB"));
        assert!(Config::load_from(&path).unwrap_err().contains("1 MiB"));

        let mut cfg = Config::default();
        cfg.save_to(&active).unwrap();
        let original = fs::read(&active).unwrap();
        cfg.bindings.insert(
            "left".into(),
            format!("{}Alt+Left", " ".repeat(MAX_BYTES as usize)),
        );
        assert!(cfg.export_to(&path, &active).unwrap_err().contains("1 MiB"));
        assert!(cfg.save_to(&active).unwrap_err().contains("1 MiB"));
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(fs::read(&active).unwrap(), original);
    }

    #[test]
    fn refuses_to_export_over_active_settings_even_if_not_yet_created() {
        let dir = TempDir::new();
        let active = dir.path("Huaji/settings.json");
        let cfg = Config::default();
        assert!(cfg
            .export_to(&active, &active)
            .unwrap_err()
            .contains("活动配置"));
        assert!(!dir.path("Huaji").exists());
        #[cfg(windows)]
        {
            for alias in [
                "HUAJI/SETTINGS.JSON",
                "Huaji/settings.json.",
                "Huaji/settings.json ",
            ] {
                assert!(cfg.export_to(&dir.path(alias), &active).is_err(), "{alias}");
            }
            assert!(!dir.path("Huaji").exists());
        }
        cfg.save_to(&active).unwrap();
        let original = fs::read(&active).unwrap();
        let alias = dir.path("Huaji/./settings.json");
        assert!(cfg
            .export_to(&alias, &active)
            .unwrap_err()
            .contains("活动配置"));
        #[cfg(windows)]
        {
            let alias = dir.path("HUAJI/SETTINGS.JSON");
            assert!(cfg
                .export_to(&alias, &active)
                .unwrap_err()
                .contains("活动配置"));
            let stream = dir.path("Huaji/settings.json:backup");
            assert!(cfg.export_to(&stream, &active).is_err());
            assert!(Config::import(&stream).is_err());
        }
        assert_eq!(fs::read(&active).unwrap(), original);
    }
}
