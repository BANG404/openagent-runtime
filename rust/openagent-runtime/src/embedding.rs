use fastembed::{
    InitOptionsUserDefined, Pooling, QuantizationMode, TextEmbedding, TokenizerFiles,
    UserDefinedEmbeddingModel,
};
use std::path::{Path, PathBuf};

const MODEL_FILE: &str = "model_quantized.onnx";
const CONFIG_FILE: &str = "config.json";
const TOKENIZER_FILE: &str = "tokenizer.json";
const TOKENIZER_CONFIG_FILE: &str = "tokenizer_config.json";
const SPECIAL_TOKENS_FILE: &str = "special_tokens_map.json";

pub use openagent_protocol::{
    EMBEDDING_DIMENSIONS as MODEL_DIMENSIONS, EMBEDDING_MODEL_ID as MODEL_ID,
    EMBEDDING_MODEL_VERSION as MODEL_VERSION,
};

fn read_model_file(model_dir: &Path, name: &str) -> Result<Vec<u8>, String> {
    let path = model_dir.join(name);
    std::fs::read(&path).map_err(|error| {
        format!(
            "failed to read embedding resource {}: {error}",
            path.display()
        )
    })
}

pub fn load_bundled_model(model_dir: PathBuf) -> Result<TextEmbedding, String> {
    let tokenizer_files = TokenizerFiles {
        tokenizer_file: read_model_file(&model_dir, TOKENIZER_FILE)?,
        config_file: read_model_file(&model_dir, CONFIG_FILE)?,
        special_tokens_map_file: read_model_file(&model_dir, SPECIAL_TOKENS_FILE)?,
        tokenizer_config_file: read_model_file(&model_dir, TOKENIZER_CONFIG_FILE)?,
    };
    let model =
        UserDefinedEmbeddingModel::new(read_model_file(&model_dir, MODEL_FILE)?, tokenizer_files)
            .with_pooling(Pooling::Mean)
            .with_quantization(QuantizationMode::Dynamic);

    TextEmbedding::try_new_from_user_defined(model, InitOptionsUserDefined::new())
        .map_err(|error| format!("failed to initialize bundled embedding model: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_bundle_reports_the_resource_path() {
        let missing = PathBuf::from("missing-embedding-model");
        let error = match load_bundled_model(missing.clone()) {
            Ok(_) => panic!("bundle should be absent"),
            Err(error) => error,
        };

        assert!(error.contains(&missing.join(TOKENIZER_FILE).display().to_string()));
    }
}
