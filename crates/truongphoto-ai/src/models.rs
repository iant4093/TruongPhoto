use crate::AiError;
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;
use truongphoto_core::AiTier;

/// A single downloadable file belonging to a local AI model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelFileSpec {
    pub filename: &'static str,
    pub url: &'static str,
    pub expected_sha256: Option<&'static str>,
    pub approx_bytes: u64,
}

/// Describes a downloadable model or offline map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelSpec {
    pub id: &'static str,
    pub name: &'static str,
    pub role: &'static str,
    pub license: &'static str,
    pub hf_repo: &'static str,
    pub tier: Option<AiTier>,
    pub approx_bytes: u64,
    pub files: &'static [ModelFileSpec],
}

const SIGLIP2_BASE_FILES: &[ModelFileSpec] = &[
    ModelFileSpec {
        filename: "onnx/vision_model_fp16.onnx",
        url: "https://huggingface.co/onnx-community/siglip2-base-patch16-224-ONNX/resolve/dedd1e35000301332db9d8d769b3c0f9d5af72ad/onnx/vision_model_fp16.onnx",
        expected_sha256: Some("a1959f7bd3993a607e48839f6d01e25b876fe76afda301b028b78eef68aabd95"),
        approx_bytes: 186_039_516,
    },
    ModelFileSpec {
        filename: "onnx/text_model_fp16.onnx",
        url: "https://huggingface.co/onnx-community/siglip2-base-patch16-224-ONNX/resolve/dedd1e35000301332db9d8d769b3c0f9d5af72ad/onnx/text_model_fp16.onnx",
        expected_sha256: Some("711da56ada0a4aa11c7dd3320df741081a3cae4f0ae1b5e5c6d5b294738d0eb0"),
        approx_bytes: 564_862_230,
    },
    ModelFileSpec {
        filename: "tokenizer.json",
        url: "https://huggingface.co/onnx-community/siglip2-base-patch16-224-ONNX/resolve/dedd1e35000301332db9d8d769b3c0f9d5af72ad/tokenizer.json",
        expected_sha256: Some("cb9140fae3ac5122c972d37adf83e1248471a38147ad76f8215c8872c6fd8322"),
        approx_bytes: 34_363_039,
    },
];

const SIGLIP2_LARGE_FILES: &[ModelFileSpec] = &[
    ModelFileSpec {
        filename: "onnx/vision_model_fp16.onnx",
        url: "https://huggingface.co/onnx-community/siglip2-large-patch16-256-ONNX/resolve/c03fb63ddd5fe363212cbd08110f92a35250db6a/onnx/vision_model_fp16.onnx",
        expected_sha256: Some("f7f719385d406bde52e638069d04fc82453deff9df6aad69426375a78450fd1a"),
        approx_bytes: 632_433_061,
    },
    ModelFileSpec {
        filename: "onnx/text_model_fp16.onnx",
        url: "https://huggingface.co/onnx-community/siglip2-large-patch16-256-ONNX/resolve/c03fb63ddd5fe363212cbd08110f92a35250db6a/onnx/text_model_fp16.onnx",
        expected_sha256: Some("bf7195836ddeb5beea9277e689ffa8142cbdbb375e2e4b699487f50234884280"),
        approx_bytes: 1_131_647_648,
    },
    ModelFileSpec {
        filename: "tokenizer.json",
        url: "https://huggingface.co/onnx-community/siglip2-large-patch16-256-ONNX/resolve/c03fb63ddd5fe363212cbd08110f92a35250db6a/tokenizer.json",
        expected_sha256: Some("cb9140fae3ac5122c972d37adf83e1248471a38147ad76f8215c8872c6fd8322"),
        approx_bytes: 34_363_039,
    },
];

const SIGLIP2_SO400M_FILES: &[ModelFileSpec] = &[
    ModelFileSpec {
        filename: "onnx/vision_model_fp16.onnx",
        url: "https://huggingface.co/onnx-community/siglip2-so400m-patch14-384-ONNX/resolve/8ecf3f2bbb135bec33f4bb721c11479bf6a8a254/onnx/vision_model_fp16.onnx",
        expected_sha256: Some("7eff9ceb868eceea1aed8d9c5fa3da358eec042abf3f2c8bced5d97de065f9f3"),
        approx_bytes: 857_034_174,
    },
    ModelFileSpec {
        filename: "onnx/text_model_fp16.onnx",
        url: "https://huggingface.co/onnx-community/siglip2-so400m-patch14-384-ONNX/resolve/8ecf3f2bbb135bec33f4bb721c11479bf6a8a254/onnx/text_model_fp16.onnx",
        expected_sha256: Some("21086ca63010a7f9a4310c362ff351f26499f64461c942a0a71732daaba226ac"),
        approx_bytes: 1_416_135_143,
    },
    ModelFileSpec {
        filename: "tokenizer.json",
        url: "https://huggingface.co/onnx-community/siglip2-so400m-patch14-384-ONNX/resolve/8ecf3f2bbb135bec33f4bb721c11479bf6a8a254/tokenizer.json",
        expected_sha256: Some("cb9140fae3ac5122c972d37adf83e1248471a38147ad76f8215c8872c6fd8322"),
        approx_bytes: 34_363_039,
    },
];

const YUNET_FILES: &[ModelFileSpec] = &[ModelFileSpec {
    filename: "face_detection_yunet_2023mar.onnx",
    url: "https://huggingface.co/opencv/face_detection_yunet/resolve/3cc26e7f1014a5ee5d74a42acee58bafc9d0a310/face_detection_yunet_2023mar.onnx",
    expected_sha256: Some("8f2383e4dd3cfbb4553ea8718107fc0423210dc964f9f4280604804ed2552fa4"),
    approx_bytes: 232_589,
}];

const AURAFACE_FILES: &[ModelFileSpec] = &[ModelFileSpec {
    filename: "glintr100.onnx",
    url: "https://huggingface.co/fal/AuraFace-v1/resolve/af6d057c9b0ec4071d4c49c80e3539258798b609/glintr100.onnx",
    expected_sha256: Some("a7933ea5330113b01c9b60351d8f4c33003f145d8470ac5f0e52ee2effe25c60"),
    approx_bytes: 260_694_151,
}];

const PP_OCRV6_DET_FILES: &[ModelFileSpec] = &[
    ModelFileSpec {
        filename: "inference.onnx",
        url: "https://huggingface.co/PaddlePaddle/PP-OCRv6_small_det_onnx/resolve/28fe5895c24fd108c19eb3e8479f4ab385fbfc62/inference.onnx",
        expected_sha256: Some("d73e0058b7a8086bbd57f3d10b8bcd4ff95363f67e06e2762b5e814fe9c9410e"),
        approx_bytes: 9_880_512,
    },
    ModelFileSpec {
        filename: "inference.yml",
        url: "https://huggingface.co/PaddlePaddle/PP-OCRv6_small_det_onnx/resolve/28fe5895c24fd108c19eb3e8479f4ab385fbfc62/inference.yml",
        expected_sha256: Some("193f435274bf9f0b5f71a929bbfbcf148282df7e633b34e7c373e8f44741b516"),
        approx_bytes: 885,
    },
];

const PP_OCRV6_REC_FILES: &[ModelFileSpec] = &[
    ModelFileSpec {
        filename: "inference.onnx",
        url: "https://huggingface.co/PaddlePaddle/PP-OCRv6_small_rec_onnx/resolve/b8f84f0b80c529de40b4fbb3544b84fa7233a513/inference.onnx",
        expected_sha256: Some("5435fd747c9e0efe15a96d0b378d5bd157e9492ed8fd80edf08f30d02fa24634"),
        approx_bytes: 21_159_378,
    },
    ModelFileSpec {
        filename: "inference.yml",
        url: "https://huggingface.co/PaddlePaddle/PP-OCRv6_small_rec_onnx/resolve/b8f84f0b80c529de40b4fbb3544b84fa7233a513/inference.yml",
        expected_sha256: Some("ab078671bb49f06228eadccd34f1bb501e157f7a047095ffb943ba81512c77d1"),
        approx_bytes: 150_579,
    },
];

// PP-OCRv6 medium: same input shapes, DB thresholds and character dict as the small models
// (their `inference.yml` files differ only in `model_name`). URLs are pinned to a commit so the
// SHA-256 checks stay valid if the repos change.
const PP_OCRV6_MEDIUM_DET_FILES: &[ModelFileSpec] = &[
    ModelFileSpec {
        filename: "inference.onnx",
        url: "https://huggingface.co/PaddlePaddle/PP-OCRv6_medium_det_onnx/resolve/61323801669c338b7891481ec7bac61ce31b576a/inference.onnx",
        expected_sha256: Some("eb13b44b25bb36f89528b68720af8a61d9cf381176107f465db1757b65d086e1"),
        approx_bytes: 62_032_837,
    },
    ModelFileSpec {
        filename: "inference.yml",
        url: "https://huggingface.co/PaddlePaddle/PP-OCRv6_medium_det_onnx/resolve/61323801669c338b7891481ec7bac61ce31b576a/inference.yml",
        expected_sha256: Some("7298d5ead546584af2504d03355f881ac7a7bc0eb1e282d3e159277c1d0af871"),
        approx_bytes: 886,
    },
];

const PP_OCRV6_MEDIUM_REC_FILES: &[ModelFileSpec] = &[
    ModelFileSpec {
        filename: "inference.onnx",
        url: "https://huggingface.co/PaddlePaddle/PP-OCRv6_medium_rec_onnx/resolve/50c7eacafc52fa7bcf4194e8cd08e46f8558504b/inference.onnx",
        expected_sha256: Some("9c09abf0957f7968c7586464b7397b84ad2387a0497a351af40e9acc71b673ba"),
        approx_bytes: 76_554_979,
    },
    ModelFileSpec {
        filename: "inference.yml",
        url: "https://huggingface.co/PaddlePaddle/PP-OCRv6_medium_rec_onnx/resolve/50c7eacafc52fa7bcf4194e8cd08e46f8558504b/inference.yml",
        expected_sha256: Some("991b700facf5b50a7de193468207d5f4255b538dde0d312ae3b7c7a9b6873129"),
        approx_bytes: 150_580,
    },
];

const GEMMA4_E2B_FILES: &[ModelFileSpec] = &[ModelFileSpec {
    filename: "gemma-4-E2B-it-Q4_0.gguf",
    url:
        "https://huggingface.co/ggml-org/gemma-4-E2B-it-GGUF/resolve/2a8538c2e2d4687953a86c422c7c623cfd022880/gemma-4-E2B-it-Q4_0.gguf",
    expected_sha256: Some("8e30dff3ac4c8434c49a7036fa15564bdbb6044e42bf04550bf1a096ad7e6a52"),
    approx_bytes: 2_841_481_184,
}];

const GEMMA4_E4B_FILES: &[ModelFileSpec] = &[ModelFileSpec {
    filename: "gemma-4-E4B-it-Q4_0.gguf",
    url:
        "https://huggingface.co/ggml-org/gemma-4-E4B-it-GGUF/resolve/8903cb408c7df39cde2ed15fac397e6d7be92951/gemma-4-E4B-it-Q4_0.gguf",
    expected_sha256: Some("a555b900214b477d8880e7832e0b8925e139b0159640036b09fe472b6f2097f2"),
    approx_bytes: 4_590_807_392,
}];

const QWEN35_4B_FILES: &[ModelFileSpec] = &[ModelFileSpec {
    filename: "Qwen3.5-4B-Q4_K_M.gguf",
    url: "https://huggingface.co/ggml-org/Qwen3.5-4B-GGUF/resolve/8d43d974efc48399cb58957ad49c8b26bf5a109c/Qwen3.5-4B-Q4_K_M.gguf",
    expected_sha256: Some("217002fa8008ef4fc6d548353a3aebef055a96e6ff8e0e2c0953ef8254a89c14"),
    approx_bytes: 3_032_091_584,
}];

// Google's official quantization-aware-trained Q4_0 build. The chat sidecar treats the first file
// as the model and the second as the vision projector (mmproj) used for visual double-checks.
const GEMMA4_12B_FILES: &[ModelFileSpec] = &[
    ModelFileSpec {
        filename: "gemma-4-12b-it-qat-q4_0.gguf",
        url: "https://huggingface.co/google/gemma-4-12B-it-qat-q4_0-gguf/resolve/29d097773436b69ff9feafd636ab4cf873786537/gemma-4-12b-it-qat-q4_0.gguf",
        expected_sha256: Some("93567e57a8fe10b23569b9d9ec38cd005deedf71e29477c421a4b83f418a538b"),
        approx_bytes: 6_975_879_296,
    },
    ModelFileSpec {
        filename: "mmproj-gemma-4-12b-it-qat-q4_0.gguf",
        url: "https://huggingface.co/google/gemma-4-12B-it-qat-q4_0-gguf/resolve/29d097773436b69ff9feafd636ab4cf873786537/mmproj-gemma-4-12b-it-qat-q4_0.gguf",
        expected_sha256: Some("cb018338a7538a9814d994bfe54644c71eb7ed54e31eae2f721e45fd3c260da7"),
        approx_bytes: 175_115_616,
    },
];

const GEMMA4_26B_A4B_FILES: &[ModelFileSpec] = &[
    ModelFileSpec {
        filename: "gemma-4-26B-A4B-it-Q4_0.gguf",
        url: "https://huggingface.co/ggml-org/gemma-4-26B-A4B-it-GGUF/resolve/1ca99aae748b4b01f609fa51eb23682ee5f00b85/gemma-4-26B-A4B-it-Q4_0.gguf",
        expected_sha256: Some("d208665ab1cd3a69f7a9a4bc59430e8448c8093d9b06334f566ac59d6d504a03"),
        approx_bytes: 14_618_145_824,
    },
    ModelFileSpec {
        filename: "mmproj-gemma-4-26B-A4B-it-Q8_0.gguf",
        url: "https://huggingface.co/ggml-org/gemma-4-26B-A4B-it-GGUF/resolve/1ca99aae748b4b01f609fa51eb23682ee5f00b85/mmproj-gemma-4-26B-A4B-it-Q8_0.gguf",
        expected_sha256: Some("cc4e855736da450bf1e162d8cccfe0ad685727d0c9e04ef7dd8d884f3121039b"),
        approx_bytes: 806_408_320,
    },
];

const WORLD_BASEMAP_PMTILES_FILES: &[ModelFileSpec] = &[ModelFileSpec {
    filename: "world-z0-z6.pmtiles",
    // Zoom 0-6 extract of the Protomaps daily build 20261129, hosted on this project's
    // `basemap-20261129` pre-release (the old build.protomaps.com/world-z0-z6 URL is gone).
    // Installers bundle the same file, so this download is only a fallback.
    url: "https://github.com/iant4093/TruongPhoto/releases/download/basemap-20261129/world-z0-z6.pmtiles",
    expected_sha256: Some("c3cfa55ab04da34648c8b32884ed0448b49c7406715cad9c9bebfa711c389265"),
    approx_bytes: 45_147_986,
}];

// The byte counts from each pinned revision also determine whether a
// cold chat start fits within the machine's memory reserves.
const fn download_bytes(files: &[ModelFileSpec]) -> u64 {
    let mut total = 0;
    let mut i = 0;
    while i < files.len() {
        total += files[i].approx_bytes;
        i += 1;
    }
    total
}

/// Pinned model and offline map downloads.
pub const MODEL_MANIFEST: &[ModelSpec] = &[
    ModelSpec {
        id: "siglip2-base",
        name: "SigLIP2 Base (Tier 1)",
        role: "vision_tier1",
        license: "Apache-2.0",
        hf_repo: "onnx-community/siglip2-base-patch16-224-ONNX",
        tier: Some(AiTier::Tier1),
        approx_bytes: download_bytes(SIGLIP2_BASE_FILES),
        files: SIGLIP2_BASE_FILES,
    },
    ModelSpec {
        id: "siglip2-large",
        name: "SigLIP2 Large (Tier 2)",
        role: "vision_tier2",
        license: "Apache-2.0",
        hf_repo: "onnx-community/siglip2-large-patch16-256-ONNX",
        tier: Some(AiTier::Tier2),
        approx_bytes: download_bytes(SIGLIP2_LARGE_FILES),
        files: SIGLIP2_LARGE_FILES,
    },
    ModelSpec {
        id: "siglip2-so400m",
        name: "SigLIP2 So400m (Tier 3)",
        role: "vision_tier3",
        license: "Apache-2.0",
        hf_repo: "onnx-community/siglip2-so400m-patch14-384-ONNX",
        tier: Some(AiTier::Tier3),
        approx_bytes: download_bytes(SIGLIP2_SO400M_FILES),
        files: SIGLIP2_SO400M_FILES,
    },
    ModelSpec {
        id: "yunet",
        name: "YuNet Face Detector",
        role: "face_detector",
        license: "MIT",
        hf_repo: "opencv/face_detection_yunet",
        tier: None,
        approx_bytes: download_bytes(YUNET_FILES),
        files: YUNET_FILES,
    },
    ModelSpec {
        id: "auraface-v1",
        name: "AuraFace-v1 Face Embedder",
        role: "face_embedder",
        license: "Apache-2.0",
        hf_repo: "fal/AuraFace-v1",
        tier: None,
        approx_bytes: download_bytes(AURAFACE_FILES),
        files: AURAFACE_FILES,
    },
    ModelSpec {
        id: "pp-ocrv6-det",
        name: "PP-OCRv6 Small Detector",
        role: "ocr_det",
        license: "Apache-2.0",
        hf_repo: "PaddlePaddle/PP-OCRv6_small_det_onnx",
        tier: None,
        approx_bytes: download_bytes(PP_OCRV6_DET_FILES),
        files: PP_OCRV6_DET_FILES,
    },
    ModelSpec {
        id: "pp-ocrv6-rec",
        name: "PP-OCRv6 Small Recognizer",
        role: "ocr_rec",
        license: "Apache-2.0",
        hf_repo: "PaddlePaddle/PP-OCRv6_small_rec_onnx",
        tier: None,
        approx_bytes: download_bytes(PP_OCRV6_REC_FILES),
        files: PP_OCRV6_REC_FILES,
    },
    ModelSpec {
        id: "pp-ocrv6-medium-det",
        name: "PP-OCRv6 Medium Detector",
        role: "ocr_det",
        license: "Apache-2.0",
        hf_repo: "PaddlePaddle/PP-OCRv6_medium_det_onnx",
        tier: None,
        approx_bytes: download_bytes(PP_OCRV6_MEDIUM_DET_FILES),
        files: PP_OCRV6_MEDIUM_DET_FILES,
    },
    ModelSpec {
        id: "pp-ocrv6-medium-rec",
        name: "PP-OCRv6 Medium Recognizer",
        role: "ocr_rec",
        license: "Apache-2.0",
        hf_repo: "PaddlePaddle/PP-OCRv6_medium_rec_onnx",
        tier: None,
        approx_bytes: download_bytes(PP_OCRV6_MEDIUM_REC_FILES),
        files: PP_OCRV6_MEDIUM_REC_FILES,
    },
    ModelSpec {
        id: "gemma4-e2b",
        name: "Gemma 4 E2B Chat (Tier 1)",
        role: "chat_tier1",
        license: "Apache-2.0",
        hf_repo: "ggml-org/gemma-4-E2B-it-GGUF",
        tier: Some(AiTier::Tier1),
        approx_bytes: download_bytes(GEMMA4_E2B_FILES),
        files: GEMMA4_E2B_FILES,
    },
    ModelSpec {
        id: "gemma4-e4b",
        name: "Gemma 4 E4B Chat (Tier 2 Default)",
        role: "chat_tier2",
        license: "Apache-2.0",
        hf_repo: "ggml-org/gemma-4-E4B-it-GGUF",
        tier: Some(AiTier::Tier2),
        approx_bytes: download_bytes(GEMMA4_E4B_FILES),
        files: GEMMA4_E4B_FILES,
    },
    ModelSpec {
        id: "qwen3.5-4b",
        name: "Qwen 3.5 4B Chat (Tier 2 Alt)",
        role: "chat_tier2_alt",
        license: "Apache-2.0",
        hf_repo: "ggml-org/Qwen3.5-4B-GGUF",
        tier: Some(AiTier::Tier2),
        approx_bytes: download_bytes(QWEN35_4B_FILES),
        files: QWEN35_4B_FILES,
    },
    ModelSpec {
        id: "gemma4-12b",
        name: "Gemma 4 12B Chat + VLM (Tier 2+)",
        role: "chat_tier2_plus",
        license: "Apache-2.0",
        hf_repo: "google/gemma-4-12B-it-qat-q4_0-gguf",
        tier: None,
        approx_bytes: download_bytes(GEMMA4_12B_FILES),
        files: GEMMA4_12B_FILES,
    },
    ModelSpec {
        id: "gemma4-26b-a4b",
        name: "Gemma 4 26B-A4B Chat + VLM (Tier 3)",
        role: "chat_tier3",
        license: "Apache-2.0",
        hf_repo: "ggml-org/gemma-4-26B-A4B-it-GGUF",
        tier: Some(AiTier::Tier3),
        approx_bytes: download_bytes(GEMMA4_26B_A4B_FILES),
        files: GEMMA4_26B_A4B_FILES,
    },
    ModelSpec {
        id: "world-basemap-pmtiles",
        name: "Offline World Basemap (PMTiles)",
        role: "map_basemap",
        license: "ODbL/BSD",
        hf_repo: "Protomaps / OpenStreetMap",
        tier: None,
        approx_bytes: download_bytes(WORLD_BASEMAP_PMTILES_FILES),
        files: WORLD_BASEMAP_PMTILES_FILES,
    },
];

/// Looks up a model specification by its canonical ID.
pub fn find_model_spec(model_id: &str) -> Option<&'static ModelSpec> {
    MODEL_MANIFEST.iter().find(|spec| spec.id == model_id)
}

/// Returns the local directory for a given model ID under `models_dir`.
pub fn model_dir(models_dir: &Path, model_id: &str) -> PathBuf {
    models_dir.join(model_id)
}

/// Returns `true` when every file in `spec` exists as a non-empty regular file on disk.
pub fn is_model_installed(models_dir: &Path, spec: &ModelSpec) -> bool {
    let base = model_dir(models_dir, spec.id);
    spec.files
        .iter()
        .all(|f| std::fs::metadata(base.join(f.filename)).is_ok_and(|m| m.is_file() && m.len() > 0))
}

fn validate_rel_filename(filename: &str) -> Result<PathBuf, AiError> {
    let p = Path::new(filename);
    if p.is_absolute() || filename.is_empty() {
        return Err(AiError::InvalidInput(format!(
            "invalid model filename `{filename}`"
        )));
    }
    let mut clean = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Normal(c) => clean.push(c),
            _ => {
                return Err(AiError::InvalidInput(format!(
                    "unsafe path traversal in model filename `{filename}`"
                )));
            }
        }
    }
    Ok(clean)
}

// Called only by explicit downloads. Checking a multi-GB file must not
// block request handling or keep a response open until the resume point.
async fn hash_existing(path: &Path, cancel: &CancellationToken) -> Result<(Sha256, u64), AiError> {
    let path = path.to_owned();
    let token = cancel.clone();
    tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut file = std::fs::File::open(path)?;
        let mut buf = vec![0u8; 512 * 1024];
        let mut hash = Sha256::new();
        let mut bytes = 0u64;
        loop {
            if token.is_cancelled() {
                return Err(AiError::Cancelled);
            }
            let count = file.read(&mut buf)?;
            if count == 0 {
                return Ok((hash, bytes));
            }
            hash.update(&buf[..count]);
            bytes += count as u64;
        }
    })
    .await
    .map_err(|e| AiError::ModelDownload(format!("file verification: {e}")))?
}

async fn finish_download(
    part: PathBuf,
    dest: PathBuf,
    cancel: &CancellationToken,
) -> Result<(), AiError> {
    if cancel.is_cancelled() {
        return Err(AiError::Cancelled);
    }
    // Keep a verified part file if the destination is temporarily in use.
    tokio::task::spawn_blocking(move || {
        truongphoto_core::process::rename_with_windows_retry(&part, &dest)
    })
    .await
    .map_err(|e| AiError::ModelDownload(format!("rename join error: {e}")))??;
    Ok(())
}

/// Streaming HTTP downloader with incremental SHA-256 verification and atomic `.part` swap.
#[derive(Debug, Clone)]
pub struct ModelDownloader {
    client: reqwest::Client,
}

impl Default for ModelDownloader {
    fn default() -> Self {
        Self::new().expect("default reqwest client builds cleanly")
    }
}

impl ModelDownloader {
    /// Constructs a `ModelDownloader` with a rustls-backed streaming HTTP client.
    pub fn new() -> Result<Self, AiError> {
        let client = reqwest::Client::builder()
            .user_agent("TruongPhoto/0.1")
            .connect_timeout(std::time::Duration::from_secs(30))
            .read_timeout(std::time::Duration::from_secs(120))
            .build()
            .map_err(|e| AiError::ModelDownload(e.to_string()))?;
        Ok(Self { client })
    }

    /// Constructs a `ModelDownloader` wrapping a caller-provided `reqwest::Client`.
    pub fn with_client(client: reqwest::Client) -> Self {
        Self { client }
    }

    /// Downloads all files for `spec` into `<models_dir>/<spec.id>/`, verifying optional
    /// SHA-256 digests and returning a `{ filename -> sha256_hex }` manifest.
    pub async fn download_model<F>(
        &self,
        models_dir: &Path,
        spec: &ModelSpec,
        cancel: CancellationToken,
        mut on_progress: F,
    ) -> Result<HashMap<String, String>, AiError>
    where
        F: FnMut(u64, u64) + Send,
    {
        let target_dir = model_dir(models_dir, spec.id);
        self.download_files_into(&target_dir, spec.files, cancel, &mut on_progress)
            .await
    }

    /// Downloads an arbitrary slice of `ModelFileSpec` items into `target_dir`.
    pub async fn download_files_into<F>(
        &self,
        target_dir: &Path,
        files: &[ModelFileSpec],
        cancel: CancellationToken,
        mut on_progress: F,
    ) -> Result<HashMap<String, String>, AiError>
    where
        F: FnMut(u64, u64) + Send,
    {
        tokio::fs::create_dir_all(target_dir).await?;
        let total_hint: u64 = files.iter().map(|f| f.approx_bytes).sum();
        let mut completed_bytes: u64 = 0;
        let mut manifest = HashMap::with_capacity(files.len());

        for file_spec in files {
            let (digest, file_bytes) = self
                .download_single_file(
                    target_dir,
                    file_spec.filename,
                    file_spec.url,
                    file_spec.expected_sha256,
                    file_spec.approx_bytes,
                    completed_bytes,
                    total_hint,
                    &cancel,
                    &mut on_progress,
                )
                .await?;
            completed_bytes = completed_bytes.saturating_add(file_bytes);
            manifest.insert(file_spec.filename.to_string(), digest);
        }

        Ok(manifest)
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_single_file<F>(
        &self,
        target_dir: &Path,
        filename: &str,
        url: &str,
        expected_sha256: Option<&str>,
        approx_bytes: u64,
        prior_bytes: u64,
        total_hint: u64,
        cancel: &CancellationToken,
        on_progress: &mut F,
    ) -> Result<(String, u64), AiError>
    where
        F: FnMut(u64, u64) + Send,
    {
        if cancel.is_cancelled() {
            return Err(AiError::Cancelled);
        }

        let rel_path = validate_rel_filename(filename)?;
        let final_path = target_dir.join(&rel_path);
        let part_path = PathBuf::from(format!("{}.part", final_path.display()));

        if let Some(expected) = expected_sha256 {
            if tokio::fs::metadata(&final_path)
                .await
                .is_ok_and(|m| m.is_file() && m.len() > 0)
            {
                let (hash, size) = hash_existing(&final_path, cancel).await?;
                let digest = hex::encode(hash.finalize());
                if digest.eq_ignore_ascii_case(expected.trim()) {
                    let done = prior_bytes.saturating_add(size);
                    on_progress(done, total_hint.max(done));
                    return Ok((digest, size));
                }
            }
        } else if let Ok(meta) = tokio::fs::metadata(&final_path).await {
            if meta.is_file() && meta.len() > 0 {
                let existing_len = meta.len();
                // Verify existing file length against remote Content-Length when reachable so
                // truncated/corrupt files are re-downloaded instead of permanently stuck.
                let remote_len = tokio::select! {
                    _ = cancel.cancelled() => return Err(AiError::Cancelled),
                    result = self.client.head(url).send() => result,
                }
                .ok()
                .filter(|r| r.status().is_success())
                .and_then(|r| r.content_length());
                if remote_len.is_none_or(|len| len == existing_len) {
                    let effective_total = total_hint.max(prior_bytes.saturating_add(existing_len));
                    on_progress(prior_bytes.saturating_add(existing_len), effective_total);
                    return Ok((String::new(), existing_len));
                }
            }
        }

        if let Some(parent) = final_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        // Check whether a partial download exists so large model files can resume via HTTP Range.
        let (mut hasher, mut existing_part_len) = if tokio::fs::metadata(&part_path)
            .await
            .is_ok_and(|m| m.is_file() && m.len() > 0)
        {
            hash_existing(&part_path, cancel).await?
        } else {
            (Sha256::new(), 0)
        };
        if existing_part_len > 0 {
            // Cancellation or a failed rename can leave a complete .part.
            // A range request at EOF would return 416 and discard the download.
            if let Some(expected) = expected_sha256 {
                let digest = hex::encode(hasher.clone().finalize());
                if digest.eq_ignore_ascii_case(expected.trim()) {
                    finish_download(part_path, final_path, cancel).await?;
                    let done = prior_bytes.saturating_add(existing_part_len);
                    on_progress(done, total_hint.max(done));
                    return Ok((digest, existing_part_len));
                }
            }
        }

        let mut req = self.client.get(url);
        if existing_part_len > 0 {
            req = req.header(
                reqwest::header::RANGE,
                format!("bytes={existing_part_len}-"),
            );
        }

        let mut resp = tokio::select! {
            _ = cancel.cancelled() => return Err(AiError::Cancelled),
            res = req.send() => {
                res.map_err(|e| AiError::ModelDownload(format!("GET {url}: {e}")))?
            }
        };

        // If the existing `.part` exceeded the remote file (416), discard it and retry from byte 0.
        if existing_part_len > 0 && resp.status() == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
            let _ = tokio::fs::remove_file(&part_path).await;
            existing_part_len = 0;
            resp = tokio::select! {
                _ = cancel.cancelled() => return Err(AiError::Cancelled),
                res = self.client.get(url).send() => {
                    res.map_err(|e| AiError::ModelDownload(format!("GET {url}: {e}")))?
                }
            };
        }

        if !resp.status().is_success() {
            return Err(AiError::ModelDownload(format!(
                "HTTP {} downloading {url}",
                resp.status()
            )));
        }

        // Validate `Content-Range` on 206 Partial Content so a proxy/upstream returning a different
        // offset never appends corrupt bytes onto a stale `.part` file.
        let range_matches_offset = existing_part_len > 0
            && resp.status() == reqwest::StatusCode::PARTIAL_CONTENT
            && resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|cr| {
                    cr.trim()
                        .starts_with(&format!("bytes {existing_part_len}-"))
                });
        if existing_part_len > 0
            && resp.status() == reqwest::StatusCode::PARTIAL_CONTENT
            && !range_matches_offset
        {
            let _ = tokio::fs::remove_file(&part_path).await;
            existing_part_len = 0;
            resp = tokio::select! {
                _ = cancel.cancelled() => return Err(AiError::Cancelled),
                res = self.client.get(url).send() => {
                    res.map_err(|e| AiError::ModelDownload(format!("GET {url}: {e}")))?
                }
            };
            if !resp.status().is_success() {
                return Err(AiError::ModelDownload(format!(
                    "HTTP {} downloading {url}",
                    resp.status()
                )));
            }
        }

        let is_resumed =
            existing_part_len > 0 && resp.status() == reqwest::StatusCode::PARTIAL_CONTENT;
        let resumed_offset = if is_resumed { existing_part_len } else { 0 };

        let exact_content_len = resp
            .content_length()
            .map(|rem| rem.saturating_add(resumed_offset));
        let content_len = exact_content_len.unwrap_or(approx_bytes.max(resumed_offset));
        let effective_total = total_hint.max(prior_bytes.saturating_add(content_len));

        let mut downloaded_this_file: u64 = resumed_offset;
        let mut file = if is_resumed {
            on_progress(
                prior_bytes.saturating_add(downloaded_this_file),
                effective_total,
            );
            tokio::fs::OpenOptions::new()
                .append(true)
                .open(&part_path)
                .await?
        } else {
            // A 200 response to a range request restarts from byte zero.
            hasher = Sha256::new();
            let _ = tokio::fs::remove_file(&part_path).await;
            tokio::fs::File::create(&part_path).await?
        };
        let mut stream = resp.bytes_stream();

        loop {
            let next_chunk = tokio::select! {
                _ = cancel.cancelled() => {
                    drop(file);
                    // Keep `.part` on cancellation so resuming later does not re-download GBs.
                    return Err(AiError::Cancelled);
                }
                chunk = stream.next() => chunk,
            };

            let Some(chunk_res) = next_chunk else {
                break;
            };

            let chunk = match chunk_res {
                Ok(c) => c,
                Err(e) => {
                    drop(file);
                    return Err(AiError::ModelDownload(format!(
                        "stream error for {url}: {e}"
                    )));
                }
            };

            if let Err(e) = file.write_all(&chunk).await {
                drop(file);
                // Keep what was downloaded (a later try resumes from it, like after Cancel).
                if e.kind() == std::io::ErrorKind::StorageFull {
                    return Err(AiError::ModelDownload(
                        "Not enough disk space. Free some space and try again; the download picks up where it stopped."
                            .to_string(),
                    ));
                }
                return Err(AiError::Io(e));
            }
            hasher.update(&chunk);
            downloaded_this_file = downloaded_this_file.saturating_add(chunk.len() as u64);
            on_progress(
                prior_bytes.saturating_add(downloaded_this_file),
                effective_total,
            );
        }

        if let Err(e) = file.flush().await {
            drop(file);
            let _ = tokio::fs::remove_file(&part_path).await;
            return Err(AiError::Io(e));
        }
        drop(file);

        if downloaded_this_file == 0 {
            let _ = tokio::fs::remove_file(&part_path).await;
            return Err(AiError::ModelDownload(format!(
                "empty 0-byte download for {url}"
            )));
        }

        if let Some(expected_len) = exact_content_len {
            if downloaded_this_file != expected_len {
                let _ = tokio::fs::remove_file(&part_path).await;
                return Err(AiError::ModelDownload(format!(
                    "truncated download for {url}: expected {expected_len} bytes, got {downloaded_this_file}"
                )));
            }
        }

        let actual_sha256 = hex::encode(hasher.finalize());
        if let Some(expected) = expected_sha256 {
            let expected_norm = expected.trim().to_ascii_lowercase();
            if actual_sha256 != expected_norm {
                let _ = tokio::fs::remove_file(&part_path).await;
                return Err(AiError::ChecksumMismatch {
                    expected: expected_norm,
                    actual: actual_sha256,
                });
            }
        }

        finish_download(part_path, final_path, cancel).await?;
        Ok((actual_sha256, downloaded_this_file))
    }
}
