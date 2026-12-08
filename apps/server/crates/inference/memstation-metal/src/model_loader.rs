//! Direct Hugging Face safetensors model resolution, mmap weight loading,
//! OCP MXFP8 (E4M3FN + E8M0) / MLX Affine / BF16 / F16 / F32 dequantization,
//! tied/untied 2-row FP32 binary classifier head extraction, and exact
//! full-row orthogonal Hadamard/DHT weight rotation + INT8 quantization.

use crate::error::{MetalError, Result};
use half::{bf16, f16};
use memmap2::Mmap;
use safetensors::{Dtype, SafeTensors};
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use tokenizers::Tokenizer;

/// Precomputed OCP E4M3FN (1 sign, 4 exp bias 7, 3 mantissa, no inf, 0x7F/0xFF=NaN) LUT.
static E4M3FN_LUT: LazyLock<[f32; 256]> = LazyLock::new(|| {
    let mut lut = [0.0f32; 256];
    for b in 0u32..256 {
        let sign = if (b & 0x80) != 0 { -1.0f32 } else { 1.0f32 };
        let exp = (b >> 3) & 0x0F;
        let mant = b & 0x07;
        lut[b as usize] = if exp == 0 {
            sign * (mant as f32) * 2.0f32.powi(-9)
        } else if exp == 15 && mant == 7 {
            0.0f32
        } else {
            sign * (1.0f32 + (mant as f32) / 8.0f32) * 2.0f32.powi((exp as i32) - 7)
        };
    }
    lut
});

/// Precomputed OCP E8M0 shared exponent LUT (`2^(s - 127)` for `s < 255`, `0.0` for NaN `255`).
static E8M0_LUT: LazyLock<[f32; 256]> = LazyLock::new(|| {
    let mut lut = [0.0f32; 256];
    for s in 0u32..256 {
        lut[s as usize] = if s == 255 {
            0.0f32
        } else if s == 0 {
            2.0f32.powi(-127)
        } else {
            f32::from_bits(s << 23)
        };
    }
    lut
});

#[inline]
pub fn decode_e4m3fn(byte: u8) -> f32 {
    E4M3FN_LUT[byte as usize]
}

#[inline]
pub fn decode_e8m0(scale: u8) -> f32 {
    E8M0_LUT[scale as usize]
}

/// Optional quantization block inside Hugging Face / MLX `config.json`.
#[derive(Debug, Clone, Deserialize)]
pub struct QuantizationConfig {
    #[serde(default = "default_group_size")]
    pub group_size: usize,
    #[serde(default = "default_bits")]
    pub bits: usize,
    #[serde(default = "default_quant_mode")]
    pub mode: String,
}

fn default_group_size() -> usize {
    64
}
fn default_bits() -> usize {
    4
}
fn default_quant_mode() -> String {
    "affine".to_string()
}

/// Deserialize `eos_token_id` / `pad_token_id` / `bos_token_id` which may be int, null, or int[].
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum SingleOrVecU32 {
    Single(u32),
    Vec(Vec<u32>),
}

impl SingleOrVecU32 {
    fn first(&self) -> Option<u32> {
        match self {
            Self::Single(v) => Some(*v),
            Self::Vec(vs) => vs.first().copied(),
        }
    }
}

/// Parsed subset of Hugging Face `config.json` needed for causal transformer execution.
#[derive(Debug, Clone, Deserialize)]
pub struct ModelConfig {
    #[serde(default)]
    pub model_type: String,
    #[serde(default)]
    pub architectures: Vec<String>,
    pub hidden_size: usize,
    pub intermediate_size: usize,
    pub num_hidden_layers: usize,
    pub num_attention_heads: usize,
    #[serde(default)]
    pub num_key_value_heads: Option<usize>,
    #[serde(default)]
    pub head_dim: Option<usize>,
    pub vocab_size: usize,
    #[serde(default = "default_rms_eps")]
    pub rms_norm_eps: f32,
    #[serde(default = "default_rope_theta")]
    pub rope_theta: f64,
    #[serde(default)]
    pub tie_word_embeddings: bool,
    #[serde(default)]
    pub attention_bias: bool,
    #[serde(default)]
    pub sliding_window: Option<usize>,
    #[serde(default)]
    pub attn_logit_softcapping: Option<f32>,
    #[serde(default)]
    pub final_logit_softcapping: Option<f32>,
    #[serde(default)]
    bos_token_id: Option<SingleOrVecU32>,
    #[serde(default)]
    eos_token_id: Option<SingleOrVecU32>,
    #[serde(default)]
    pad_token_id: Option<SingleOrVecU32>,
    #[serde(default)]
    pub quantization: Option<QuantizationConfig>,
    #[serde(default)]
    pub quantization_config: Option<QuantizationConfig>,
}

fn default_rms_eps() -> f32 {
    1e-6
}
fn default_rope_theta() -> f64 {
    10_000.0
}

impl ModelConfig {
    pub fn load_from_dir(dir: &Path) -> Result<Self> {
        let path = dir.join("config.json");
        let raw = std::fs::read_to_string(&path).map_err(|e| {
            MetalError::ModelNotFound(format!("cannot read {}: {e}", path.display()))
        })?;
        let cfg: Self = serde_json::from_str(&raw)?;
        Ok(cfg)
    }

    pub fn num_kv_heads(&self) -> usize {
        self.num_key_value_heads.unwrap_or(self.num_attention_heads)
    }

    pub fn head_dim(&self) -> usize {
        self.head_dim
            .unwrap_or_else(|| self.hidden_size / self.num_attention_heads.max(1))
    }

    pub fn bos_token_id(&self) -> Option<u32> {
        self.bos_token_id.as_ref().and_then(|v| v.first())
    }

    pub fn eos_token_id(&self) -> Option<u32> {
        self.eos_token_id.as_ref().and_then(|v| v.first())
    }

    pub fn pad_token_id(&self) -> Option<u32> {
        self.pad_token_id.as_ref().and_then(|v| v.first())
    }

    pub fn quant(&self) -> Option<&QuantizationConfig> {
        self.quantization
            .as_ref()
            .or(self.quantization_config.as_ref())
    }
}

/// Token IDs resolved from `config.json` + `tokenizer_config.json` + `tokenizer.json`.
#[derive(Debug, Clone, Copy)]
pub struct SpecialTokens {
    pub bos_id: Option<u32>,
    pub eos_id: Option<u32>,
    pub pad_id: u32,
}

/// Load `tokenizer.json` and resolve special token IDs from a model directory.
pub fn load_tokenizer_and_specials(
    dir: &Path,
    cfg: &ModelConfig,
) -> Result<(Tokenizer, SpecialTokens)> {
    let tok_path = dir.join("tokenizer.json");
    let tokenizer = Tokenizer::from_file(&tok_path).map_err(|e| {
        MetalError::Tokenizer(format!("failed to load {}: {e}", tok_path.display()))
    })?;

    let mut bos_id = cfg.bos_token_id();
    let mut eos_id = cfg.eos_token_id();
    let mut pad_id = cfg.pad_token_id();

    let tc_path = dir.join("tokenizer_config.json");
    if let Ok(raw) = std::fs::read_to_string(&tc_path)
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
    {
        let extract_tok = |field: &str| -> Option<u32> {
            let entry = val.get(field)?;
            let text = if let Some(s) = entry.as_str() {
                s
            } else {
                entry.get("content")?.as_str()?
            };
            tokenizer.token_to_id(text)
        };
        if bos_id.is_none() {
            bos_id = extract_tok("bos_token");
        }
        if eos_id.is_none() {
            eos_id = extract_tok("eos_token");
        }
        if pad_id.is_none() {
            pad_id = extract_tok("pad_token");
        }
    }

    let resolved_pad = pad_id.or(eos_id).unwrap_or(0);
    Ok((
        tokenizer,
        SpecialTokens {
            bos_id,
            eos_id,
            pad_id: resolved_pad,
        },
    ))
}

/// List candidate Hugging Face hub cache directories in standard precedence order.
pub fn hf_hub_cache_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(hub) = std::env::var("HF_HUB_CACHE") {
        let trimmed = hub.trim();
        if !trimmed.is_empty() {
            dirs.push(PathBuf::from(trimmed));
        }
    }
    if let Ok(home) = std::env::var("HF_HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            dirs.push(PathBuf::from(trimmed).join("hub"));
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            dirs.push(PathBuf::from(trimmed).join(".cache/huggingface/hub"));
        }
    }
    dirs
}

/// Look up a cached Hugging Face model snapshot directory locally without network access.
pub fn lookup_local_hf_snapshot(repo_id: &str) -> Option<PathBuf> {
    let trimmed = repo_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    let folder = format!("models--{}", trimmed.replace('/', "--"));
    for hub_dir in hf_hub_cache_dirs() {
        let model_root = hub_dir.join(&folder);
        if !model_root.is_dir() {
            continue;
        }
        let snaps_dir = model_root.join("snapshots");
        // Prefer refs/main when present and valid.
        let ref_main = model_root.join("refs/main");
        if let Ok(rev) = std::fs::read_to_string(&ref_main) {
            let rev = rev.trim();
            if !rev.is_empty() {
                let candidate = snaps_dir.join(rev);
                if candidate.join("config.json").is_file() {
                    return Some(candidate);
                }
            }
        }
        if let Ok(entries) = std::fs::read_dir(&snaps_dir) {
            let mut candidates: Vec<PathBuf> = entries
                .filter_map(|e| e.ok().map(|x| x.path()))
                .filter(|p| p.join("config.json").is_file())
                .collect();
            candidates.sort();
            if let Some(best) = candidates.pop() {
                return Some(best);
            }
        }
    }
    None
}

/// Resolve a model identifier (local directory or Hugging Face `owner/name`) to a
/// local directory containing `config.json`, `tokenizer.json`, and `.safetensors` files.
pub fn resolve_model_path(model_id: &str) -> Result<PathBuf> {
    let trimmed = model_id.trim();
    if trimmed.is_empty() {
        return Err(MetalError::ModelNotFound("empty model id".to_string()));
    }
    let direct = Path::new(trimmed);
    if direct.exists() {
        return Ok(direct.to_path_buf());
    }
    if let Some(cached) = lookup_local_hf_snapshot(trimmed) {
        return Ok(cached);
    }

    // Download via hf-hub 1.0.0 blocking API.
    let (owner, name) = trimmed.split_once('/').unwrap_or(("", trimmed));
    let client = hf_hub::HFClientSync::new().map_err(|e| {
        MetalError::ModelNotFound(format!("failed to create hf-hub client for {trimmed}: {e}"))
    })?;
    let path = client
        .model(owner, name)
        .snapshot_download()
        .send()
        .map_err(|e| {
            MetalError::ModelNotFound(format!("failed to download HF repo {trimmed}: {e}"))
        })?;
    Ok(path)
}

/// Discover locally cached Hugging Face reranker repositories (excluding GGUF).
pub fn discover_cached_models() -> Vec<String> {
    discover_cached_hf_repos(|lower| lower.contains("rerank") && !lower.contains("gguf"))
}

/// Discover locally cached Hugging Face embedding repositories (excluding rerankers & GGUF).
pub fn discover_cached_embed_models() -> Vec<String> {
    discover_cached_hf_repos(|lower| {
        if lower.contains("rerank") || lower.contains("gguf") {
            return false;
        }
        lower.contains("embed")
            || lower.contains("bge-")
            || lower.contains("gte-")
            || lower.contains("e5-")
    })
}

fn discover_cached_hf_repos(predicate: impl Fn(&str) -> bool) -> Vec<String> {
    let mut found = BTreeSet::new();
    for dir in hf_hub_cache_dirs() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(|s| s.to_string()) else {
                continue;
            };
            if !name.starts_with("models--") {
                continue;
            }
            if !predicate(&name.to_ascii_lowercase()) {
                continue;
            }
            let snaps = path.join("snapshots");
            let has_snap = std::fs::read_dir(&snaps)
                .map(|mut it| it.next().is_some())
                .unwrap_or(false);
            if !has_snap {
                continue;
            }
            let repo = name.trim_start_matches("models--").replace("--", "/");
            if !repo.is_empty() {
                found.insert(repo);
            }
        }
    }
    found.into_iter().collect()
}

/// Metadata for a single tensor inside a memory-mapped safetensors shard.
#[derive(Debug, Clone)]
pub struct TensorMeta {
    pub shard_idx: usize,
    pub dtype: Dtype,
    pub shape: Vec<usize>,
    pub byte_start: usize,
    pub byte_end: usize,
}

#[derive(Debug, Deserialize)]
struct SafetensorsIndex {
    weight_map: HashMap<String, String>,
}

/// Zero-copy mmap store over single-file or sharded Hugging Face `.safetensors` weights.
pub struct SafetensorsStore {
    shards: Vec<Mmap>,
    tensors: HashMap<String, TensorMeta>,
}

impl SafetensorsStore {
    pub fn open_dir(dir: &Path) -> Result<Self> {
        let index_path = dir.join("model.safetensors.index.json");
        let indexed_paths: Vec<PathBuf> = if index_path.is_file() {
            let raw = std::fs::read_to_string(&index_path)?;
            let idx: SafetensorsIndex = serde_json::from_str(&raw)?;
            let unique: BTreeSet<String> = idx.weight_map.into_values().collect();
            unique.into_iter().map(|f| dir.join(f)).collect()
        } else {
            Vec::new()
        };

        let shard_paths: Vec<PathBuf> =
            if !indexed_paths.is_empty() && indexed_paths.iter().all(|p| p.is_file()) {
                indexed_paths
            } else {
                let single = dir.join("model.safetensors");
                if single.is_file() {
                    vec![single]
                } else {
                    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)?
                        .filter_map(|e| e.ok().map(|x| x.path()))
                        .filter(|p| {
                            p.extension()
                                .and_then(|ext| ext.to_str())
                                .is_some_and(|ext| ext == "safetensors")
                        })
                        .collect();
                    found.sort();
                    found
                }
            };

        if shard_paths.is_empty() {
            return Err(MetalError::Safetensors(format!(
                "no .safetensors files found in {}",
                dir.display()
            )));
        }

        let mut shards = Vec::with_capacity(shard_paths.len());
        let mut tensors = HashMap::new();

        for (shard_idx, path) in shard_paths.iter().enumerate() {
            let file = File::open(path).map_err(|e| {
                MetalError::Safetensors(format!("failed to open {}: {e}", path.display()))
            })?;
            // SAFETY: File is read-only and immutable for the lifetime of the Mmap.
            let mmap = unsafe { Mmap::map(&file) }.map_err(|e| {
                MetalError::Safetensors(format!("failed to mmap {}: {e}", path.display()))
            })?;
            let (header_len, metadata) = SafeTensors::read_metadata(&mmap).map_err(|e| {
                MetalError::Safetensors(format!(
                    "invalid safetensors header in {}: {e}",
                    path.display()
                ))
            })?;
            let data_base = 8 + header_len;
            for (name, info) in metadata.tensors() {
                let byte_start = data_base + info.data_offsets.0;
                let byte_end = data_base + info.data_offsets.1;
                if byte_end > mmap.len() || byte_start > byte_end {
                    return Err(MetalError::Safetensors(format!(
                        "tensor {name} byte offsets ({byte_start}..{byte_end}) out of range ({})",
                        mmap.len()
                    )));
                }
                tensors.insert(
                    name,
                    TensorMeta {
                        shard_idx,
                        dtype: info.dtype,
                        shape: info.shape.clone(),
                        byte_start,
                        byte_end,
                    },
                );
            }
            shards.push(mmap);
        }

        Ok(Self { shards, tensors })
    }

    pub fn contains(&self, name: &str) -> bool {
        self.tensors.contains_key(name)
    }

    pub fn meta(&self, name: &str) -> Result<&TensorMeta> {
        self.tensors
            .get(name)
            .ok_or_else(|| MetalError::Safetensors(format!("missing tensor {name:?}")))
    }

    pub fn raw_bytes(&self, name: &str) -> Result<(&TensorMeta, &[u8])> {
        let meta = self.meta(name)?;
        let bytes = &self.shards[meta.shard_idx][meta.byte_start..meta.byte_end];
        Ok((meta, bytes))
    }

    /// Load a 1D floating tensor (BF16/F16/F32) as BF16 raw `u16` bits.
    pub fn load_1d_bf16(&self, name: &str) -> Result<Vec<u16>> {
        let (meta, bytes) = self.raw_bytes(name)?;
        let n: usize = meta.shape.iter().product();
        decode_float_slice_to_bf16(bytes, meta.dtype, n)
    }

    /// Load a 1D floating tensor (BF16/F16/F32) as `f32`.
    pub fn load_1d_f32(&self, name: &str) -> Result<Vec<f32>> {
        let (meta, bytes) = self.raw_bytes(name)?;
        let n: usize = meta.shape.iter().product();
        decode_float_slice_to_f32(bytes, meta.dtype, n)
    }

    /// Infer quantization format for a projection prefix (e.g. `model.layers.0.self_attn.q_proj`).
    pub fn linear_format(&self, prefix: &str, cfg: &ModelConfig) -> Result<LinearFormat> {
        let w_name = format!("{prefix}.weight");
        let s_name = format!("{prefix}.scales");
        let b_name = format!("{prefix}.biases");
        let w_meta = self.meta(&w_name)?;

        if self.contains(&s_name) {
            let s_meta = self.meta(&s_name)?;
            let has_biases = self.contains(&b_name);
            let mode = cfg
                .quant()
                .map(|q| q.mode.to_ascii_lowercase())
                .unwrap_or_else(|| {
                    if !has_biases && s_meta.dtype == Dtype::U8 {
                        "mxfp8".to_string()
                    } else {
                        "affine".to_string()
                    }
                });
            if mode == "mxfp8" || (!has_biases && s_meta.dtype == Dtype::U8) {
                let rows = w_meta.shape[0];
                let cols = match w_meta.dtype {
                    Dtype::U32 => w_meta.shape[1] * 4,
                    Dtype::U8 => w_meta.shape[1],
                    other => {
                        return Err(MetalError::Safetensors(format!(
                            "unexpected mxfp8 weight dtype {other:?} for {w_name}"
                        )));
                    }
                };
                return Ok(LinearFormat::Mxfp8 {
                    rows,
                    cols,
                    group_size: cfg.quant().map(|q| q.group_size).unwrap_or(32),
                });
            }
            let bits = cfg.quant().map(|q| q.bits).unwrap_or(4);
            let group_size = cfg.quant().map(|q| q.group_size).unwrap_or(64);
            let rows = w_meta.shape[0];
            let cols = (w_meta.shape[1] * 32) / bits.max(1);
            return Ok(LinearFormat::Affine {
                rows,
                cols,
                bits,
                group_size,
                has_biases,
            });
        }

        if w_meta.shape.len() != 2 {
            return Err(MetalError::Safetensors(format!(
                "expected 2D weight for {w_name}, got shape {:?}",
                w_meta.shape
            )));
        }
        Ok(LinearFormat::Dense {
            rows: w_meta.shape[0],
            cols: w_meta.shape[1],
            dtype: w_meta.dtype,
        })
    }

    /// Dequantize a single row `row_idx` from a 2D weight (mxfp8, affine, BF16, F16, or F32) into `out` (`f32`).
    pub fn dequant_row_into(
        &self,
        prefix: &str,
        cfg: &ModelConfig,
        row_idx: usize,
        out: &mut [f32],
    ) -> Result<()> {
        let fmt = self.linear_format(prefix, cfg)?;
        let w_name = format!("{prefix}.weight");
        let (_, w_bytes) = self.raw_bytes(&w_name)?;

        match fmt {
            LinearFormat::Mxfp8 {
                rows,
                cols,
                group_size,
            } => {
                if row_idx >= rows || out.len() != cols {
                    return Err(MetalError::Safetensors(format!(
                        "mxfp8 row {row_idx} out of bounds ({rows}x{cols}, out={})",
                        out.len()
                    )));
                }
                let (_, s_bytes) = self.raw_bytes(&format!("{prefix}.scales"))?;
                let groups = cols / group_size;
                let w_row = &w_bytes[row_idx * cols..(row_idx + 1) * cols];
                let s_row = &s_bytes[row_idx * groups..(row_idx + 1) * groups];
                dequant_mxfp8_row(w_row, s_row, group_size, out);
            }
            LinearFormat::Affine {
                rows,
                cols,
                bits,
                group_size,
                has_biases,
            } => {
                if row_idx >= rows || out.len() != cols {
                    return Err(MetalError::Safetensors(format!(
                        "affine row {row_idx} out of bounds ({rows}x{cols})"
                    )));
                }
                let (s_meta, s_bytes) = self.raw_bytes(&format!("{prefix}.scales"))?;
                let groups = cols / group_size;
                let s_elem_sz = dtype_byte_size(s_meta.dtype)?;
                let s_row_bytes =
                    &s_bytes[row_idx * groups * s_elem_sz..(row_idx + 1) * groups * s_elem_sz];
                let scales = decode_float_slice_to_f32(s_row_bytes, s_meta.dtype, groups)?;

                let biases = if has_biases {
                    let (b_meta, b_bytes) = self.raw_bytes(&format!("{prefix}.biases"))?;
                    let b_elem_sz = dtype_byte_size(b_meta.dtype)?;
                    let b_row_bytes =
                        &b_bytes[row_idx * groups * b_elem_sz..(row_idx + 1) * groups * b_elem_sz];
                    Some(decode_float_slice_to_f32(
                        b_row_bytes,
                        b_meta.dtype,
                        groups,
                    )?)
                } else {
                    None
                };

                let words_per_row = (cols * bits) / 32;
                let w_row_bytes =
                    &w_bytes[row_idx * words_per_row * 4..(row_idx + 1) * words_per_row * 4];
                dequant_affine_row(
                    w_row_bytes,
                    &scales,
                    biases.as_deref(),
                    bits,
                    group_size,
                    out,
                )?;
            }
            LinearFormat::Dense { rows, cols, dtype } => {
                if row_idx >= rows || out.len() != cols {
                    return Err(MetalError::Safetensors(format!(
                        "dense row {row_idx} out of bounds ({rows}x{cols})"
                    )));
                }
                let elem_sz = dtype_byte_size(dtype)?;
                let row_bytes = &w_bytes[row_idx * cols * elem_sz..(row_idx + 1) * cols * elem_sz];
                let decoded = decode_float_slice_to_f32(row_bytes, dtype, cols)?;
                out.copy_from_slice(&decoded);
            }
        }
        Ok(())
    }

    /// Extract 2-row FP32 classifier weight `[w_pos, w_neg]` of length `2 * hidden_size`.
    /// Supports both tied (`tie_word_embeddings=true` -> `model.embed_tokens`) and untied (`lm_head`).
    pub fn extract_binary_head(
        &self,
        cfg: &ModelConfig,
        pos_id: u32,
        neg_id: u32,
    ) -> Result<Vec<f32>> {
        let prefix = if cfg.tie_word_embeddings {
            "model.embed_tokens"
        } else {
            if !self.contains("lm_head.weight") {
                return Err(MetalError::Safetensors(
                    "model declares tie_word_embeddings=false but has no lm_head.weight tensor"
                        .to_string(),
                ));
            }
            "lm_head"
        };
        let d = cfg.hidden_size;
        let mut head = vec![0.0f32; 2 * d];
        self.dequant_row_into(prefix, cfg, pos_id as usize, &mut head[0..d])?;
        self.dequant_row_into(prefix, cfg, neg_id as usize, &mut head[d..2 * d])?;
        Ok(head)
    }

    /// Extract raw compact embedding table data ready for direct GPU upload.
    pub fn load_embed_table(&self, cfg: &ModelConfig) -> Result<EmbedTableData> {
        let prefix = "model.embed_tokens";
        let fmt = self.linear_format(prefix, cfg)?;
        let (_, w_bytes) = self.raw_bytes(&format!("{prefix}.weight"))?;
        match fmt {
            LinearFormat::Mxfp8 {
                rows,
                cols,
                group_size,
            } => {
                let (_, s_bytes) = self.raw_bytes(&format!("{prefix}.scales"))?;
                Ok(EmbedTableData::Mxfp8 {
                    vocab_size: rows,
                    hidden_size: cols,
                    group_size,
                    weight_u8: w_bytes.to_vec(),
                    scales_u8: s_bytes.to_vec(),
                })
            }
            LinearFormat::Affine {
                rows,
                cols,
                bits,
                group_size,
                has_biases,
            } => {
                let (s_meta, s_bytes) = self.raw_bytes(&format!("{prefix}.scales"))?;
                let groups = cols / group_size;
                let scales_bf16 = decode_float_slice_to_bf16(s_bytes, s_meta.dtype, rows * groups)?;
                let biases_bf16 = if has_biases {
                    let (b_meta, b_bytes) = self.raw_bytes(&format!("{prefix}.biases"))?;
                    decode_float_slice_to_bf16(b_bytes, b_meta.dtype, rows * groups)?
                } else {
                    vec![0u16; rows * groups]
                };
                Ok(EmbedTableData::Affine {
                    vocab_size: rows,
                    hidden_size: cols,
                    bits,
                    group_size,
                    weight_u32_bytes: w_bytes.to_vec(),
                    scales_bf16,
                    biases_bf16,
                })
            }
            LinearFormat::Dense { rows, cols, dtype } => {
                let bf16_data = decode_float_slice_to_bf16(w_bytes, dtype, rows * cols)?;
                Ok(EmbedTableData::Bf16 {
                    vocab_size: rows,
                    hidden_size: cols,
                    weight_bf16: bf16_data,
                })
            }
        }
    }

    /// Dequantize and concatenate 1+ linear projection matrices along output dim (axis 0),
    /// optionally apply exact full-row orthogonal Hadamard/DHT rotation along K (axis 1),
    /// and quantize per-row symmetric INT8 (`w_i8: Vec<i8>`, `sw: Vec<f32>`).
    ///
    /// Parallelized across rows with `std::thread::scope` for fast model loading.
    pub fn load_linear_concat_i8(
        &self,
        prefixes: &[&str],
        cfg: &ModelConfig,
        rotate: bool,
    ) -> Result<QuantizedWeightI8> {
        let mut total_rows = 0usize;
        let mut k_in = 0usize;
        let mut metas = Vec::with_capacity(prefixes.len());
        for &p in prefixes {
            let fmt = self.linear_format(p, cfg)?;
            let (r, c) = fmt.shape();
            if k_in == 0 {
                k_in = c;
            } else if k_in != c {
                return Err(MetalError::Safetensors(format!(
                    "mismatched input dim concatenating {p}: expected {k_in}, got {c}"
                )));
            }
            metas.push((p, fmt, total_rows, r));
            total_rows += r;
        }
        if rotate && !supports_nax_rotation_width(k_in) {
            return Err(MetalError::InvalidConfig(format!(
                "unsupported NAX orthogonal rotation width K={k_in}"
            )));
        }

        let mut w_i8 = vec![0i8; total_rows * k_in];
        let mut sw = vec![0.0f32; total_rows];

        let num_threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(1, 16);

        for (prefix, fmt, row_offset, rows) in metas {
            let (_, w_bytes) = self.raw_bytes(&format!("{prefix}.weight"))?;
            let scales_opt = match fmt {
                LinearFormat::Mxfp8 { .. } | LinearFormat::Affine { .. } => {
                    Some(self.raw_bytes(&format!("{prefix}.scales"))?)
                }
                LinearFormat::Dense { .. } => None,
            };
            let biases_opt = match fmt {
                LinearFormat::Affine {
                    has_biases: true, ..
                } => Some(self.raw_bytes(&format!("{prefix}.biases"))?),
                _ => None,
            };

            let out_w_slice = &mut w_i8[row_offset * k_in..(row_offset + rows) * k_in];
            let out_s_slice = &mut sw[row_offset..row_offset + rows];

            let rows_per_chunk = rows.div_ceil(num_threads).max(1);
            std::thread::scope(|scope| {
                let mut w_chunks = out_w_slice.chunks_mut(rows_per_chunk * k_in);
                let mut s_chunks = out_s_slice.chunks_mut(rows_per_chunk);
                let mut start_row = 0usize;
                while let (Some(wc), Some(sc)) = (w_chunks.next(), s_chunks.next()) {
                    let chunk_rows = sc.len();
                    let local_start = start_row;
                    start_row += chunk_rows;
                    scope.spawn(move || {
                        let mut tmp = vec![0.0f32; k_in];
                        for r in 0..chunk_rows {
                            let global_r = local_start + r;
                            dequant_row_fast(
                                &fmt, w_bytes, scales_opt, biases_opt, global_r, &mut tmp,
                            );
                            if rotate {
                                nax_rotate_row_inplace(&mut tmp);
                            }
                            let mut max_abs = 0.0f32;
                            for &v in &tmp {
                                let a = v.abs();
                                if a > max_abs {
                                    max_abs = a;
                                }
                            }
                            let scale = (max_abs / 127.0f32).max(1e-8f32);
                            let inv_s = 1.0f32 / scale;
                            sc[r] = scale;
                            let dst = &mut wc[r * k_in..(r + 1) * k_in];
                            for (d, &v) in dst.iter_mut().zip(tmp.iter()) {
                                *d = (v * inv_s).round().clamp(-127.0f32, 127.0f32) as i8;
                            }
                        }
                    });
                }
            });
        }

        Ok(QuantizedWeightI8 {
            rows: total_rows,
            cols: k_in,
            weight_i8: w_i8,
            scales_f32: sw,
        })
    }
}

/// Detected storage format of a linear/embedding matrix in safetensors.
#[derive(Debug, Clone, Copy)]
pub enum LinearFormat {
    Mxfp8 {
        rows: usize,
        cols: usize,
        group_size: usize,
    },
    Affine {
        rows: usize,
        cols: usize,
        bits: usize,
        group_size: usize,
        has_biases: bool,
    },
    Dense {
        rows: usize,
        cols: usize,
        dtype: Dtype,
    },
}

impl LinearFormat {
    pub fn shape(&self) -> (usize, usize) {
        match *self {
            Self::Mxfp8 { rows, cols, .. }
            | Self::Affine { rows, cols, .. }
            | Self::Dense { rows, cols, .. } => (rows, cols),
        }
    }
}

/// Compact embedding table loaded from safetensors for direct GPU upload.
pub enum EmbedTableData {
    Mxfp8 {
        vocab_size: usize,
        hidden_size: usize,
        group_size: usize,
        weight_u8: Vec<u8>,
        scales_u8: Vec<u8>,
    },
    Affine {
        vocab_size: usize,
        hidden_size: usize,
        bits: usize,
        group_size: usize,
        weight_u32_bytes: Vec<u8>,
        scales_bf16: Vec<u16>,
        biases_bf16: Vec<u16>,
    },
    Bf16 {
        vocab_size: usize,
        hidden_size: usize,
        weight_bf16: Vec<u16>,
    },
}

/// Per-row symmetrically quantized INT8 weight matrix `[rows, cols]`.
pub struct QuantizedWeightI8 {
    pub rows: usize,
    pub cols: usize,
    pub weight_i8: Vec<i8>,
    pub scales_f32: Vec<f32>,
}

fn dtype_byte_size(dtype: Dtype) -> Result<usize> {
    match dtype {
        Dtype::BF16 | Dtype::F16 => Ok(2),
        Dtype::F32 => Ok(4),
        Dtype::U8 | Dtype::I8 => Ok(1),
        Dtype::U32 | Dtype::I32 => Ok(4),
        other => Err(MetalError::Safetensors(format!(
            "unsupported tensor dtype {other:?}"
        ))),
    }
}

fn decode_float_slice_to_f32(bytes: &[u8], dtype: Dtype, count: usize) -> Result<Vec<f32>> {
    let mut out = vec![0.0f32; count];
    match dtype {
        Dtype::BF16 => {
            for (dst, &chunk) in out.iter_mut().zip(bytes.as_chunks::<2>().0) {
                *dst = bf16::from_bits(u16::from_le_bytes(chunk)).to_f32();
            }
        }
        Dtype::F16 => {
            for (dst, &chunk) in out.iter_mut().zip(bytes.as_chunks::<2>().0) {
                *dst = f16::from_bits(u16::from_le_bytes(chunk)).to_f32();
            }
        }
        Dtype::F32 => {
            for (dst, &chunk) in out.iter_mut().zip(bytes.as_chunks::<4>().0) {
                *dst = f32::from_le_bytes(chunk);
            }
        }
        other => {
            return Err(MetalError::Safetensors(format!(
                "expected floating dtype (BF16/F16/F32), got {other:?}"
            )));
        }
    }
    Ok(out)
}

fn decode_float_slice_to_bf16(bytes: &[u8], dtype: Dtype, count: usize) -> Result<Vec<u16>> {
    let mut out = vec![0u16; count];
    match dtype {
        Dtype::BF16 => {
            for (dst, &chunk) in out.iter_mut().zip(bytes.as_chunks::<2>().0) {
                *dst = u16::from_le_bytes(chunk);
            }
        }
        Dtype::F16 => {
            for (dst, &chunk) in out.iter_mut().zip(bytes.as_chunks::<2>().0) {
                let v = f16::from_bits(u16::from_le_bytes(chunk)).to_f32();
                *dst = bf16::from_f32(v).to_bits();
            }
        }
        Dtype::F32 => {
            for (dst, &chunk) in out.iter_mut().zip(bytes.as_chunks::<4>().0) {
                let v = f32::from_le_bytes(chunk);
                *dst = bf16::from_f32(v).to_bits();
            }
        }
        other => {
            return Err(MetalError::Safetensors(format!(
                "expected floating dtype (BF16/F16/F32), got {other:?}"
            )));
        }
    }
    Ok(out)
}

#[inline]
pub fn dequant_mxfp8_row(w_row: &[u8], s_row: &[u8], group_size: usize, out: &mut [f32]) {
    let e4m3 = &*E4M3FN_LUT;
    let e8m0 = &*E8M0_LUT;
    for (g, &s_byte) in s_row.iter().enumerate() {
        let scale = e8m0[s_byte as usize];
        let base = g * group_size;
        let w_grp = &w_row[base..base + group_size];
        let o_grp = &mut out[base..base + group_size];
        for (dst, &wb) in o_grp.iter_mut().zip(w_grp.iter()) {
            *dst = e4m3[wb as usize] * scale;
        }
    }
}

pub fn dequant_affine_row(
    w_row_bytes: &[u8],
    scales: &[f32],
    biases: Option<&[f32]>,
    bits: usize,
    group_size: usize,
    out: &mut [f32],
) -> Result<()> {
    let cols = out.len();
    match bits {
        2 | 4 | 8 => {
            let per_word = 32 / bits;
            let mask = (1u32 << bits) - 1;
            for (w_idx, &chunk) in w_row_bytes.as_chunks::<4>().0.iter().enumerate() {
                let word = u32::from_le_bytes(chunk);
                let base_col = w_idx * per_word;
                for lane in 0..per_word {
                    let col = base_col + lane;
                    if col >= cols {
                        break;
                    }
                    let q = ((word >> (lane * bits)) & mask) as f32;
                    let g = col / group_size;
                    let bias = biases.map(|b| b[g]).unwrap_or(0.0);
                    out[col] = q * scales[g] + bias;
                }
            }
        }
        3 | 6 => {
            // Bit-packed stream across little-endian u32 words (MLX 3-bit / 6-bit format).
            let mask = (1u64 << bits) - 1;
            let mut bit_pos = 0usize;
            for (col, slot) in out.iter_mut().enumerate() {
                let byte_idx = bit_pos / 8;
                let bit_off = bit_pos % 8;
                let mut acc = 0u64;
                for b in 0..3 {
                    if let Some(&v) = w_row_bytes.get(byte_idx + b) {
                        acc |= (v as u64) << (8 * b);
                    }
                }
                let q = ((acc >> bit_off) & mask) as f32;
                let g = col / group_size;
                let bias = biases.map(|b| b[g]).unwrap_or(0.0);
                *slot = q * scales[g] + bias;
                bit_pos += bits;
            }
        }
        other => {
            return Err(MetalError::Safetensors(format!(
                "unsupported affine quantization bit-width {other}"
            )));
        }
    }
    Ok(())
}

fn dequant_row_fast(
    fmt: &LinearFormat,
    w_bytes: &[u8],
    scales_opt: Option<(&TensorMeta, &[u8])>,
    biases_opt: Option<(&TensorMeta, &[u8])>,
    row_idx: usize,
    out: &mut [f32],
) {
    match *fmt {
        LinearFormat::Mxfp8 {
            cols, group_size, ..
        } => {
            let (_, s_bytes) = scales_opt.unwrap();
            let groups = cols / group_size;
            let w_row = &w_bytes[row_idx * cols..(row_idx + 1) * cols];
            let s_row = &s_bytes[row_idx * groups..(row_idx + 1) * groups];
            dequant_mxfp8_row(w_row, s_row, group_size, out);
        }
        LinearFormat::Affine {
            cols,
            bits,
            group_size,
            ..
        } => {
            let (s_meta, s_bytes) = scales_opt.unwrap();
            let groups = cols / group_size;
            let s_elem = dtype_byte_size(s_meta.dtype).unwrap();
            let s_row = decode_float_slice_to_f32(
                &s_bytes[row_idx * groups * s_elem..(row_idx + 1) * groups * s_elem],
                s_meta.dtype,
                groups,
            )
            .unwrap();
            let b_row = biases_opt.map(|(b_meta, b_bytes)| {
                let b_elem = dtype_byte_size(b_meta.dtype).unwrap();
                decode_float_slice_to_f32(
                    &b_bytes[row_idx * groups * b_elem..(row_idx + 1) * groups * b_elem],
                    b_meta.dtype,
                    groups,
                )
                .unwrap()
            });
            let words_per_row = (cols * bits) / 32;
            let w_row = &w_bytes[row_idx * words_per_row * 4..(row_idx + 1) * words_per_row * 4];
            dequant_affine_row(w_row, &s_row, b_row.as_deref(), bits, group_size, out).unwrap();
        }
        LinearFormat::Dense { cols, dtype, .. } => {
            let elem = dtype_byte_size(dtype).unwrap();
            let row_bytes = &w_bytes[row_idx * cols * elem..(row_idx + 1) * cols * elem];
            let decoded = decode_float_slice_to_f32(row_bytes, dtype, cols).unwrap();
            out.copy_from_slice(&decoded);
        }
    }
}

// ---------------------------------------------------------------------------
// Exact Full-Row Symmetric Orthogonal Hadamard / DHT Rotation (H = H^T, H^2 = I)
// Matches the MSL fused SIMD kernels bit-for-bit up to FP32 rounding.
// ---------------------------------------------------------------------------

/// Supported K widths for fused full-row orthogonal Hadamard/DHT rotation.
pub const fn supports_nax_rotation_width(k: usize) -> bool {
    matches!(k, 1024 | 2048 | 2560 | 3072 | 4096 | 6144 | 9728 | 12288)
}

/// In-place normalized Sylvester Fast Walsh-Hadamard Transform (`H_n`, `n` power of 2).
#[inline]
pub fn fwht_pow2_inplace(slice: &mut [f32]) {
    let n = slice.len();
    debug_assert!(n.is_power_of_two());
    let mut h = 1usize;
    while h < n {
        let step = h * 2;
        let mut i = 0;
        while i < n {
            for j in i..i + h {
                let x = slice[j];
                let y = slice[j + h];
                slice[j] = x + y;
                slice[j + h] = x - y;
            }
            i += step;
        }
        h = step;
    }
    let inv_sqrt = 1.0f32 / (n as f32).sqrt();
    for v in slice.iter_mut() {
        *v *= inv_sqrt;
    }
}

static DHT19_COS_SIN: LazyLock<([f32; 19], [f32; 19])> = LazyLock::new(|| {
    let inv_sq = 1.0f64 / 19.0f64.sqrt();
    let mut c = [0.0f32; 19];
    let mut s = [0.0f32; 19];
    for k in 0..19 {
        let ang = 2.0 * std::f64::consts::PI * (k as f64) / 19.0;
        c[k] = (ang.cos() * inv_sq) as f32;
        s[k] = (ang.sin() * inv_sq) as f32;
    }
    (c, s)
});

/// Apply exact full-row symmetric orthogonal transform along `row` matching the MSL kernels:
/// - `K in {1024, 2048, 4096}`: `H_K` (Sylvester Hadamard `H_{K/128} (x) H_128 = H_K`)
/// - `K = 2560`: `DHT_5 (x) H_512`
/// - `K = 3072`: `DHT_3 (x) H_1024`
/// - `K = 6144`: `DHT_3 (x) H_2048`
/// - `K = 9728`: `DHT_19 (x) H_512`
/// - `K = 12288`: `DHT_3 (x) H_4096`
pub fn nax_rotate_row_inplace(row: &mut [f32]) {
    let k = row.len();
    match k {
        1024 | 2048 | 4096 => {
            fwht_pow2_inplace(row);
        }
        2560 => {
            for blk in 0..5 {
                fwht_pow2_inplace(&mut row[blk * 512..(blk + 1) * 512]);
            }
            const C0: f32 = 0.447_213_6;
            const C1: f32 = 0.563_522;
            const C2: f32 = -0.098_937_84;
            const C3: f32 = -0.624_668_96;
            const C4: f32 = -0.287_128_8;
            for i in 0..512 {
                let x0 = row[i];
                let x1 = row[512 + i];
                let x2 = row[1024 + i];
                let x3 = row[1536 + i];
                let x4 = row[2048 + i];
                row[i] = C0 * (x0 + x1 + x2 + x3 + x4);
                row[512 + i] = C0 * x0 + C1 * x1 + C2 * x2 + C3 * x3 + C4 * x4;
                row[1024 + i] = C0 * x0 + C2 * x1 + C4 * x2 + C1 * x3 + C3 * x4;
                row[1536 + i] = C0 * x0 + C3 * x1 + C1 * x2 + C4 * x3 + C2 * x4;
                row[2048 + i] = C0 * x0 + C4 * x1 + C3 * x2 + C2 * x3 + C1 * x4;
            }
        }
        3072 | 6144 | 12288 => {
            let blk_size = k / 3;
            for blk in 0..3 {
                fwht_pow2_inplace(&mut row[blk * blk_size..(blk + 1) * blk_size]);
            }
            const C0: f32 = 0.577_350_26;
            const C1: f32 = 0.211_324_87;
            const C2: f32 = -0.788_675_1;
            for i in 0..blk_size {
                let x0 = row[i];
                let x1 = row[blk_size + i];
                let x2 = row[2 * blk_size + i];
                row[i] = C0 * (x0 + x1 + x2);
                row[blk_size + i] = C0 * x0 + C1 * x1 + C2 * x2;
                row[2 * blk_size + i] = C0 * x0 + C2 * x1 + C1 * x2;
            }
        }
        9728 => {
            for blk in 0..19 {
                fwht_pow2_inplace(&mut row[blk * 512..(blk + 1) * 512]);
            }
            let (cos_tab, sin_tab) = &*DHT19_COS_SIN;
            let mut ev = [0.0f32; 9];
            let mut od = [0.0f32; 9];
            for j in 0..512 {
                let x0 = row[j];
                let mut sum_e = x0;
                for b in 1..=9 {
                    let xp = row[b * 512 + j];
                    let xm = row[(19 - b) * 512 + j];
                    let e = xp + xm;
                    ev[b - 1] = e;
                    od[b - 1] = xp - xm;
                    sum_e += e;
                }
                row[j] = cos_tab[0] * sum_e;
                let c0x0 = cos_tab[0] * x0;
                for a in 1..=9 {
                    let mut cs = c0x0;
                    let mut ss = 0.0f32;
                    let mut idx = a;
                    for b in 0..9 {
                        cs += cos_tab[idx] * ev[b];
                        ss += sin_tab[idx] * od[b];
                        idx += a;
                        if idx >= 19 {
                            idx -= 19;
                        }
                    }
                    row[a * 512 + j] = cs + ss;
                    row[(19 - a) * 512 + j] = cs - ss;
                }
            }
        }
        _ => panic!("unsupported NAX rotation width K={k}"),
    }
}
