use serde::Deserialize;
use serde_json::{Map, Value};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PipelineConfig {
    #[serde(default)]
    pub(super) modules: Vec<ModuleConfig>,
    pub(super) output: ModuleConfig,
}

impl PipelineConfig {
    pub(crate) fn generic(fourcc: &str) -> Self {
        if fourcc == "MJPG" {
            return Self {
                modules: Vec::new(),
                output: ModuleConfig::builtin("jpeg", "jpeg_passthrough"),
            };
        }
        Self {
            modules: vec![ModuleConfig::builtin("color", "to_rgb")],
            output: ModuleConfig::builtin("jpeg", "jpeg_encode"),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub(super) struct ModuleConfig {
    pub(super) id: String,
    pub(super) kind: String,
    #[serde(flatten)]
    pub(super) options: Map<String, Value>,
}

impl ModuleConfig {
    fn builtin(id: &str, kind: &str) -> Self {
        Self {
            id: id.to_owned(),
            kind: kind.to_owned(),
            options: Map::new(),
        }
    }
}
