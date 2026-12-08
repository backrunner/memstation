//! Pure-Rust Qwen3 Reranker GGUF classifier adapter (`memstation prepare-reranker`).
//!
//! Preserves all transformer tensors bit-for-bit in their original quantization and
//! dequantizes only the `"yes"` and `"no"` vocabulary rows from `output.weight`
//! (or tied `token_embd.weight`) into an FP32 `cls.output.weight` classification head.

use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use clap::Args;
use half::{bf16, f16};

const GGUF_MAGIC: &[u8; 4] = b"GGUF";
const GGUF_VERSION_3: u32 = 3;
const DEFAULT_ALIGNMENT: u64 = 32;
const GGML_POOLING_TYPE_RANK: u32 = 4;

const GGML_TYPE_F32: u32 = 0;
const GGML_TYPE_F16: u32 = 1;
const GGML_TYPE_Q4_0: u32 = 2;
const GGML_TYPE_Q4_1: u32 = 3;
const GGML_TYPE_Q5_0: u32 = 6;
const GGML_TYPE_Q5_1: u32 = 7;
const GGML_TYPE_Q8_0: u32 = 8;
const GGML_TYPE_Q8_1: u32 = 9;
const GGML_TYPE_Q2_K: u32 = 10;
const GGML_TYPE_Q3_K: u32 = 11;
const GGML_TYPE_Q4_K: u32 = 12;
const GGML_TYPE_Q5_K: u32 = 13;
const GGML_TYPE_Q6_K: u32 = 14;
const GGML_TYPE_Q8_K: u32 = 15;
const GGML_TYPE_IQ2_XXS: u32 = 16;
const GGML_TYPE_IQ2_XS: u32 = 17;
const GGML_TYPE_IQ3_XXS: u32 = 18;
const GGML_TYPE_IQ1_S: u32 = 19;
const GGML_TYPE_IQ4_NL: u32 = 20;
const GGML_TYPE_IQ3_S: u32 = 21;
const GGML_TYPE_IQ2_S: u32 = 22;
const GGML_TYPE_IQ4_XS: u32 = 23;
const GGML_TYPE_I8: u32 = 24;
const GGML_TYPE_I16: u32 = 25;
const GGML_TYPE_I32: u32 = 26;
const GGML_TYPE_I64: u32 = 27;
const GGML_TYPE_F64: u32 = 28;
const GGML_TYPE_IQ1_M: u32 = 29;
const GGML_TYPE_BF16: u32 = 30;
const GGML_TYPE_TQ1_0: u32 = 34;
const GGML_TYPE_TQ2_0: u32 = 35;

pub const QWEN3_RERANK_CHAT_TEMPLATE: &str = concat!(
    "<|im_start|>system\n",
    "Judge whether the Document meets the requirements based on the Query and the Instruct provided. ",
    "Note that the answer can only be \"yes\" or \"no\".<|im_end|>\n",
    "<|im_start|>user\n",
    "<Instruct>: Given a web search query, retrieve relevant passages that answer the query\n",
    "<Query>: {query}\n",
    "<Document>: {document}<|im_end|>\n",
    "<|im_start|>assistant\n<think>\n\n</think>\n\n"
);

#[derive(Debug, Clone, Args)]
pub struct PrepareRerankerArgs {
    /// Path to an existing trained Qwen3 Reranker GGUF file.
    pub source: PathBuf,
    /// Destination path for the adapted llama.cpp rank-classification GGUF file.
    pub destination: PathBuf,
}

#[derive(Debug, Clone, PartialEq)]
enum GgufValue {
    Uint8(u8),
    Int8(i8),
    Uint16(u16),
    Int16(i16),
    Uint32(u32),
    Int32(i32),
    Float32(f32),
    Bool(bool),
    String(String),
    Array {
        elem_type: u32,
        values: Vec<GgufValue>,
    },
    Uint64(u64),
    Int64(i64),
    Float64(f64),
}

impl GgufValue {
    fn type_id(&self) -> u32 {
        match self {
            Self::Uint8(_) => 0,
            Self::Int8(_) => 1,
            Self::Uint16(_) => 2,
            Self::Int16(_) => 3,
            Self::Uint32(_) => 4,
            Self::Int32(_) => 5,
            Self::Float32(_) => 6,
            Self::Bool(_) => 7,
            Self::String(_) => 8,
            Self::Array { .. } => 9,
            Self::Uint64(_) => 10,
            Self::Int64(_) => 11,
            Self::Float64(_) => 12,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Uint8(v) => Some(u64::from(*v)),
            Self::Uint16(v) => Some(u64::from(*v)),
            Self::Uint32(v) => Some(u64::from(*v)),
            Self::Uint64(v) => Some(*v),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
struct TensorInfo {
    name: String,
    dims: Vec<u64>,
    ggml_type: u32,
    offset: u64,
}

struct ParsedGguf {
    kvs: Vec<(String, GgufValue)>,
    tensors: Vec<TensorInfo>,
    alignment: u64,
    data_offset: u64,
}

pub fn run_prepare_reranker(args: PrepareRerankerArgs) -> Result<()> {
    let rows = prepare_qwen3_reranker_gguf(&args.source, &args.destination)?;
    println!(
        "Created {} with yes/no classifier rows {:?}",
        args.destination.display(),
        rows
    );
    Ok(())
}

/// Adapts a trained Qwen3 Reranker GGUF file into llama.cpp's rank-classification format.
/// Returns the `[yes_token_id, no_token_id]` row indices extracted from the LM head.
pub fn prepare_qwen3_reranker_gguf(source: &Path, destination: &Path) -> Result<[usize; 2]> {
    if destination.exists() {
        bail!("destination already exists; use a new output path");
    }

    let mut file =
        File::open(source).with_context(|| format!("open source GGUF {}", source.display()))?;
    let parsed = parse_gguf(&mut file)?;

    let arch = find_kv(&parsed.kvs, "general.architecture")
        .and_then(GgufValue::as_str)
        .unwrap_or_default();
    let name = find_kv(&parsed.kvs, "general.name")
        .and_then(GgufValue::as_str)
        .unwrap_or_default();
    if arch != "qwen3" || !name.to_ascii_lowercase().contains("reranker") {
        bail!("expected a trained Qwen3 Reranker GGUF (got architecture={arch:?}, name={name:?})");
    }

    if parsed.tensors.iter().any(|t| t.name == "cls.output.weight") {
        bail!("model already contains a classification head (cls.output.weight)");
    }

    let head = parsed
        .tensors
        .iter()
        .find(|t| t.name == "output.weight")
        .or_else(|| {
            parsed
                .tensors
                .iter()
                .find(|t| t.name == "token_embd.weight")
        })
        .ok_or_else(|| anyhow!("GGUF missing both output.weight and token_embd.weight"))?;

    if head.dims.len() != 2 {
        bail!(
            "expected 2D head tensor {}, got dims {:?}",
            head.name,
            head.dims
        );
    }
    let ne0 = head.dims[0] as usize;
    let ne1 = head.dims[1] as usize;

    let tokens_val = find_kv(&parsed.kvs, "tokenizer.ggml.tokens")
        .ok_or_else(|| anyhow!("GGUF missing tokenizer.ggml.tokens"))?;
    let GgufValue::Array { values, .. } = tokens_val else {
        bail!("tokenizer.ggml.tokens is not an array");
    };
    let mut yes_idx: Option<usize> = None;
    let mut no_idx: Option<usize> = None;
    for (idx, val) in values.iter().enumerate() {
        if let Some(tok) = val.as_str() {
            if tok == "yes" && yes_idx.is_none() {
                yes_idx = Some(idx);
            } else if tok == "no" && no_idx.is_none() {
                no_idx = Some(idx);
            }
        }
    }
    let yes_row = yes_idx.ok_or_else(|| anyhow!("token \"yes\" not found in vocabulary"))?;
    let no_row = no_idx.ok_or_else(|| anyhow!("token \"no\" not found in vocabulary"))?;
    if yes_row >= ne1 || no_row >= ne1 {
        bail!("yes/no token indices [{yes_row}, {no_row}] exceed head vocab rows {ne1}");
    }

    // Read & dequantize only the "yes" and "no" rows to FP32.
    let (block_size, type_size) = ggml_type_layout(head.ggml_type)?;
    if !ne0.is_multiple_of(block_size) {
        bail!(
            "head ne0 ({ne0}) is not divisible by GGML block size ({block_size}) for type {}",
            head.ggml_type
        );
    }
    let row_bytes = (ne0 / block_size) * type_size;
    let mut cls_bytes = Vec::with_capacity(ne0 * 2 * 4);
    let mut raw_row = vec![0u8; row_bytes];
    let mut f32_row = vec![0f32; ne0];

    for &row_idx in &[yes_row, no_row] {
        let seek_pos = parsed.data_offset + head.offset + (row_idx as u64) * (row_bytes as u64);
        file.seek(SeekFrom::Start(seek_pos))?;
        file.read_exact(&mut raw_row)?;
        dequantize_row(head.ggml_type, &raw_row, &mut f32_row)?;
        for &val in &f32_row {
            cls_bytes.extend_from_slice(&val.to_le_bytes());
        }
    }

    // Build filtered metadata KV list + reranker classification metadata.
    let mut out_kvs: Vec<(String, GgufValue)> = parsed
        .kvs
        .into_iter()
        .filter(|(k, _)| {
            !k.starts_with("GGUF.")
                && !k.starts_with("tokenizer.chat_template")
                && k != "qwen3.pooling_type"
                && k != "qwen3.classifier.output_labels"
        })
        .collect();
    out_kvs.push((
        "qwen3.pooling_type".into(),
        GgufValue::Uint32(GGML_POOLING_TYPE_RANK),
    ));
    out_kvs.push((
        "qwen3.classifier.output_labels".into(),
        GgufValue::Array {
            elem_type: 8,
            values: vec![
                GgufValue::String("yes".into()),
                GgufValue::String("no".into()),
            ],
        },
    ));
    out_kvs.push((
        "tokenizer.chat_template.rerank".into(),
        GgufValue::String(QWEN3_RERANK_CHAT_TEMPLATE.into()),
    ));

    // Plan output tensors: copy all original tensors except `output.weight`, then append `cls.output.weight`.
    let alignment = parsed.alignment;
    let mut kept_tensors: Vec<(TensorInfo, u64, u64)> = Vec::new();
    let mut next_offset: u64 = 0;

    for t in &parsed.tensors {
        if t.name == "output.weight" {
            continue;
        }
        let nbytes = tensor_byte_size(&t.dims, t.ggml_type)?;
        let out_info = TensorInfo {
            name: t.name.clone(),
            dims: t.dims.clone(),
            ggml_type: t.ggml_type,
            offset: next_offset,
        };
        kept_tensors.push((out_info, parsed.data_offset + t.offset, nbytes));
        next_offset = align_up(next_offset + nbytes, alignment);
    }

    let cls_info = TensorInfo {
        name: "cls.output.weight".into(),
        dims: vec![ne0 as u64, 2],
        ggml_type: GGML_TYPE_F32,
        offset: next_offset,
    };

    if let Some(parent) = destination.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let out_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .with_context(|| format!("create destination GGUF {}", destination.display()))?;
    let mut writer = BufWriter::new(out_file);

    // Write GGUF v3 header.
    writer.write_all(GGUF_MAGIC)?;
    writer.write_all(&GGUF_VERSION_3.to_le_bytes())?;
    writer.write_all(&((kept_tensors.len() + 1) as u64).to_le_bytes())?;
    writer.write_all(&(out_kvs.len() as u64).to_le_bytes())?;

    for (key, value) in &out_kvs {
        write_gguf_string(&mut writer, key)?;
        writer.write_all(&value.type_id().to_le_bytes())?;
        write_gguf_value(&mut writer, value)?;
    }

    for (info, _, _) in &kept_tensors {
        write_tensor_info(&mut writer, info)?;
    }
    write_tensor_info(&mut writer, &cls_info)?;

    // Align to data block start.
    writer.flush()?;
    let header_pos = writer.stream_position()?;
    let data_start = align_up(header_pos, alignment);
    write_zeros(&mut writer, (data_start - header_pos) as usize)?;

    // Stream each preserved tensor raw without loading the entire model into RAM.
    let mut copy_buf = vec![0u8; 1024 * 1024];
    let mut cur_rel_offset: u64 = 0;
    for (info, src_abs_offset, nbytes) in &kept_tensors {
        if info.offset > cur_rel_offset {
            write_zeros(&mut writer, (info.offset - cur_rel_offset) as usize)?;
            cur_rel_offset = info.offset;
        }
        file.seek(SeekFrom::Start(*src_abs_offset))?;
        let mut remaining = *nbytes;
        while remaining > 0 {
            let chunk = (remaining as usize).min(copy_buf.len());
            file.read_exact(&mut copy_buf[..chunk])?;
            writer.write_all(&copy_buf[..chunk])?;
            remaining -= chunk as u64;
        }
        cur_rel_offset += *nbytes;
    }

    if cls_info.offset > cur_rel_offset {
        write_zeros(&mut writer, (cls_info.offset - cur_rel_offset) as usize)?;
    }
    writer.write_all(&cls_bytes)?;
    writer.flush()?;

    Ok([yes_row, no_row])
}

fn find_kv<'a>(kvs: &'a [(String, GgufValue)], key: &str) -> Option<&'a GgufValue> {
    kvs.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

fn align_up(value: u64, alignment: u64) -> u64 {
    let a = alignment.max(1);
    let rem = value % a;
    if rem == 0 { value } else { value + (a - rem) }
}

fn write_zeros<W: Write>(w: &mut W, mut count: usize) -> Result<()> {
    const ZEROS: [u8; 256] = [0u8; 256];
    while count > 0 {
        let n = count.min(ZEROS.len());
        w.write_all(&ZEROS[..n])?;
        count -= n;
    }
    Ok(())
}

fn parse_gguf(file: &mut File) -> Result<ParsedGguf> {
    file.seek(SeekFrom::Start(0))?;
    let mut reader = BufReader::new(file);

    let mut magic = [0u8; 4];
    reader.read_exact(&mut magic)?;
    if &magic != GGUF_MAGIC {
        bail!("invalid GGUF magic header");
    }
    let version = read_u32(&mut reader)?;
    if version != 2 && version != 3 {
        bail!("unsupported GGUF version {version} (expected 2 or 3)");
    }
    let tensor_count = read_u64(&mut reader)? as usize;
    let kv_count = read_u64(&mut reader)? as usize;

    let mut kvs = Vec::with_capacity(kv_count);
    for _ in 0..kv_count {
        let key = read_gguf_string(&mut reader)?;
        let ty = read_u32(&mut reader)?;
        let value = read_gguf_value(&mut reader, ty)?;
        kvs.push((key, value));
    }

    let alignment = find_kv(&kvs, "general.alignment")
        .and_then(GgufValue::as_u64)
        .filter(|&a| a > 0)
        .unwrap_or(DEFAULT_ALIGNMENT);

    let mut tensors = Vec::with_capacity(tensor_count);
    for _ in 0..tensor_count {
        let name = read_gguf_string(&mut reader)?;
        let n_dims = read_u32(&mut reader)? as usize;
        let mut dims = Vec::with_capacity(n_dims);
        for _ in 0..n_dims {
            dims.push(read_u64(&mut reader)?);
        }
        let ggml_type = read_u32(&mut reader)?;
        let offset = read_u64(&mut reader)?;
        tensors.push(TensorInfo {
            name,
            dims,
            ggml_type,
            offset,
        });
    }

    let pos = reader.stream_position()?;
    let data_offset = align_up(pos, alignment);

    Ok(ParsedGguf {
        kvs,
        tensors,
        alignment,
        data_offset,
    })
}

fn read_u8<R: Read>(r: &mut R) -> Result<u8> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}
fn read_i8<R: Read>(r: &mut R) -> Result<i8> {
    Ok(read_u8(r)? as i8)
}
fn read_u16<R: Read>(r: &mut R) -> Result<u16> {
    let mut b = [0u8; 2];
    r.read_exact(&mut b)?;
    Ok(u16::from_le_bytes(b))
}
fn read_i16<R: Read>(r: &mut R) -> Result<i16> {
    let mut b = [0u8; 2];
    r.read_exact(&mut b)?;
    Ok(i16::from_le_bytes(b))
}
fn read_u32<R: Read>(r: &mut R) -> Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}
fn read_i32<R: Read>(r: &mut R) -> Result<i32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(i32::from_le_bytes(b))
}
fn read_u64<R: Read>(r: &mut R) -> Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}
fn read_i64<R: Read>(r: &mut R) -> Result<i64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(i64::from_le_bytes(b))
}
fn read_f32<R: Read>(r: &mut R) -> Result<f32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(f32::from_le_bytes(b))
}
fn read_f64<R: Read>(r: &mut R) -> Result<f64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(f64::from_le_bytes(b))
}

fn read_gguf_string<R: Read>(r: &mut R) -> Result<String> {
    let len = read_u64(r)? as usize;
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Ok(String::from_utf8(buf)?)
}

fn read_gguf_value<R: Read>(r: &mut R, ty: u32) -> Result<GgufValue> {
    Ok(match ty {
        0 => GgufValue::Uint8(read_u8(r)?),
        1 => GgufValue::Int8(read_i8(r)?),
        2 => GgufValue::Uint16(read_u16(r)?),
        3 => GgufValue::Int16(read_i16(r)?),
        4 => GgufValue::Uint32(read_u32(r)?),
        5 => GgufValue::Int32(read_i32(r)?),
        6 => GgufValue::Float32(read_f32(r)?),
        7 => GgufValue::Bool(read_u8(r)? != 0),
        8 => GgufValue::String(read_gguf_string(r)?),
        9 => {
            let elem_type = read_u32(r)?;
            let len = read_u64(r)? as usize;
            let mut values = Vec::with_capacity(len.min(1024 * 1024));
            for _ in 0..len {
                values.push(read_gguf_value(r, elem_type)?);
            }
            GgufValue::Array { elem_type, values }
        }
        10 => GgufValue::Uint64(read_u64(r)?),
        11 => GgufValue::Int64(read_i64(r)?),
        12 => GgufValue::Float64(read_f64(r)?),
        other => bail!("unsupported GGUF value type {other}"),
    })
}

fn write_gguf_string<W: Write>(w: &mut W, s: &str) -> Result<()> {
    w.write_all(&(s.len() as u64).to_le_bytes())?;
    w.write_all(s.as_bytes())?;
    Ok(())
}

fn write_gguf_value<W: Write>(w: &mut W, val: &GgufValue) -> Result<()> {
    match val {
        GgufValue::Uint8(v) => w.write_all(&[*v])?,
        GgufValue::Int8(v) => w.write_all(&[*v as u8])?,
        GgufValue::Uint16(v) => w.write_all(&v.to_le_bytes())?,
        GgufValue::Int16(v) => w.write_all(&v.to_le_bytes())?,
        GgufValue::Uint32(v) => w.write_all(&v.to_le_bytes())?,
        GgufValue::Int32(v) => w.write_all(&v.to_le_bytes())?,
        GgufValue::Float32(v) => w.write_all(&v.to_le_bytes())?,
        GgufValue::Bool(v) => w.write_all(&[u8::from(*v)])?,
        GgufValue::String(s) => write_gguf_string(w, s)?,
        GgufValue::Array { elem_type, values } => {
            w.write_all(&elem_type.to_le_bytes())?;
            w.write_all(&(values.len() as u64).to_le_bytes())?;
            for item in values {
                write_gguf_value(w, item)?;
            }
        }
        GgufValue::Uint64(v) => w.write_all(&v.to_le_bytes())?,
        GgufValue::Int64(v) => w.write_all(&v.to_le_bytes())?,
        GgufValue::Float64(v) => w.write_all(&v.to_le_bytes())?,
    }
    Ok(())
}

fn write_tensor_info<W: Write>(w: &mut W, info: &TensorInfo) -> Result<()> {
    write_gguf_string(w, &info.name)?;
    w.write_all(&(info.dims.len() as u32).to_le_bytes())?;
    for &d in &info.dims {
        w.write_all(&d.to_le_bytes())?;
    }
    w.write_all(&info.ggml_type.to_le_bytes())?;
    w.write_all(&info.offset.to_le_bytes())?;
    Ok(())
}

/// Returns `(block_size_elements, block_byte_size)` for a GGML tensor dtype.
fn ggml_type_layout(ggml_type: u32) -> Result<(usize, usize)> {
    Ok(match ggml_type {
        GGML_TYPE_F32 => (1, 4),
        GGML_TYPE_F16 | GGML_TYPE_BF16 => (1, 2),
        GGML_TYPE_Q4_0 => (32, 18),
        GGML_TYPE_Q4_1 => (32, 20),
        GGML_TYPE_Q5_0 => (32, 22),
        GGML_TYPE_Q5_1 => (32, 24),
        GGML_TYPE_Q8_0 => (32, 34),
        GGML_TYPE_Q8_1 => (32, 36),
        GGML_TYPE_Q2_K => (256, 84),
        GGML_TYPE_Q3_K => (256, 110),
        GGML_TYPE_Q4_K => (256, 144),
        GGML_TYPE_Q5_K => (256, 176),
        GGML_TYPE_Q6_K => (256, 210),
        GGML_TYPE_Q8_K => (256, 292),
        GGML_TYPE_IQ2_XXS => (256, 66),
        GGML_TYPE_IQ2_XS => (256, 74),
        GGML_TYPE_IQ3_XXS => (256, 98),
        GGML_TYPE_IQ1_S => (256, 50),
        GGML_TYPE_IQ4_NL => (32, 18),
        GGML_TYPE_IQ3_S => (256, 110),
        GGML_TYPE_IQ2_S => (256, 82),
        GGML_TYPE_IQ4_XS => (256, 136),
        GGML_TYPE_I8 => (1, 1),
        GGML_TYPE_I16 => (1, 2),
        GGML_TYPE_I32 => (1, 4),
        GGML_TYPE_I64 | GGML_TYPE_F64 => (1, 8),
        GGML_TYPE_IQ1_M => (256, 56),
        GGML_TYPE_TQ1_0 => (256, 54),
        GGML_TYPE_TQ2_0 => (256, 66),
        other => bail!("unsupported GGML tensor type id {other}"),
    })
}

fn tensor_byte_size(dims: &[u64], ggml_type: u32) -> Result<u64> {
    let (block_size, type_size) = ggml_type_layout(ggml_type)?;
    let ne0 = dims.first().copied().unwrap_or(0);
    let rows: u64 = dims.iter().skip(1).copied().product::<u64>().max(1);
    if !ne0.is_multiple_of(block_size as u64) {
        bail!("tensor ne0 ({ne0}) not divisible by block_size ({block_size})");
    }
    let row_bytes = (ne0 / (block_size as u64)) * (type_size as u64);
    Ok(row_bytes * rows)
}

fn decode_f16_le(bytes: &[u8]) -> f32 {
    f16::from_le_bytes([bytes[0], bytes[1]]).to_f32()
}

fn decode_bf16_le(bytes: &[u8]) -> f32 {
    bf16::from_le_bytes([bytes[0], bytes[1]]).to_f32()
}

fn dequantize_row(ggml_type: u32, src: &[u8], dst: &mut [f32]) -> Result<()> {
    match ggml_type {
        GGML_TYPE_F32 => {
            for (i, chunk) in src.as_chunks::<4>().0.iter().enumerate() {
                dst[i] = f32::from_le_bytes(*chunk);
            }
        }
        GGML_TYPE_F16 => {
            for (i, chunk) in src.as_chunks::<2>().0.iter().enumerate() {
                dst[i] = decode_f16_le(chunk);
            }
        }
        GGML_TYPE_BF16 => {
            for (i, chunk) in src.as_chunks::<2>().0.iter().enumerate() {
                dst[i] = decode_bf16_le(chunk);
            }
        }
        GGML_TYPE_Q8_0 => {
            for (b, block) in src.as_chunks::<34>().0.iter().enumerate() {
                let d = decode_f16_le(&block[0..2]);
                let base = b * 32;
                for j in 0..32 {
                    dst[base + j] = f32::from(block[2 + j] as i8) * d;
                }
            }
        }
        GGML_TYPE_Q4_0 => {
            for (b, block) in src.as_chunks::<18>().0.iter().enumerate() {
                let d = decode_f16_le(&block[0..2]);
                let base = b * 32;
                for j in 0..16 {
                    let byte = block[2 + j];
                    let lo = (byte & 0x0F) as i8 - 8;
                    let hi = (byte >> 4) as i8 - 8;
                    dst[base + j] = f32::from(lo) * d;
                    dst[base + 16 + j] = f32::from(hi) * d;
                }
            }
        }
        GGML_TYPE_Q4_1 => {
            for (b, block) in src.as_chunks::<20>().0.iter().enumerate() {
                let d = decode_f16_le(&block[0..2]);
                let m = decode_f16_le(&block[2..4]);
                let base = b * 32;
                for j in 0..16 {
                    let byte = block[4 + j];
                    dst[base + j] = f32::from(byte & 0x0F) * d + m;
                    dst[base + 16 + j] = f32::from(byte >> 4) * d + m;
                }
            }
        }
        GGML_TYPE_Q5_0 => {
            for (b, block) in src.as_chunks::<22>().0.iter().enumerate() {
                let d = decode_f16_le(&block[0..2]);
                let qh = u32::from_le_bytes([block[2], block[3], block[4], block[5]]);
                let base = b * 32;
                for j in 0..16 {
                    let byte = block[6 + j];
                    let xh0 = ((qh >> j) & 1) << 4;
                    let xh1 = ((qh >> (j + 12)) & 0x10) as u8;
                    let q0 = ((byte & 0x0F) | (xh0 as u8)) as i8 - 16;
                    let q1 = ((byte >> 4) | xh1) as i8 - 16;
                    dst[base + j] = f32::from(q0) * d;
                    dst[base + 16 + j] = f32::from(q1) * d;
                }
            }
        }
        GGML_TYPE_Q5_1 => {
            for (b, block) in src.as_chunks::<24>().0.iter().enumerate() {
                let d = decode_f16_le(&block[0..2]);
                let m = decode_f16_le(&block[2..4]);
                let qh = u32::from_le_bytes([block[4], block[5], block[6], block[7]]);
                let base = b * 32;
                for j in 0..16 {
                    let byte = block[8 + j];
                    let xh0 = (((qh >> j) & 1) << 4) as u8;
                    let xh1 = ((qh >> (j + 12)) & 0x10) as u8;
                    let q0 = (byte & 0x0F) | xh0;
                    let q1 = (byte >> 4) | xh1;
                    dst[base + j] = f32::from(q0) * d + m;
                    dst[base + 16 + j] = f32::from(q1) * d + m;
                }
            }
        }
        GGML_TYPE_Q4_K => {
            for (b, block) in src.as_chunks::<144>().0.iter().enumerate() {
                let d = decode_f16_le(&block[0..2]);
                let dmin = decode_f16_le(&block[2..4]);
                let scales = &block[4..16];
                let qs = &block[16..144];
                let mut out_idx = b * 256;
                let mut is = 0usize;
                for chunk in 0..4 {
                    let (sc1, m1) = get_scale_min_k4(is, scales);
                    let (sc2, m2) = get_scale_min_k4(is + 1, scales);
                    let d1 = d * f32::from(sc1);
                    let min1 = dmin * f32::from(m1);
                    let d2 = d * f32::from(sc2);
                    let min2 = dmin * f32::from(m2);
                    let q = &qs[chunk * 32..(chunk + 1) * 32];
                    for &byte in q {
                        dst[out_idx] = d1 * f32::from(byte & 0x0F) - min1;
                        out_idx += 1;
                    }
                    for &byte in q {
                        dst[out_idx] = d2 * f32::from(byte >> 4) - min2;
                        out_idx += 1;
                    }
                    is += 2;
                }
            }
        }
        GGML_TYPE_Q5_K => {
            for (b, block) in src.as_chunks::<176>().0.iter().enumerate() {
                let d = decode_f16_le(&block[0..2]);
                let dmin = decode_f16_le(&block[2..4]);
                let scales = &block[4..16];
                let qh = &block[16..48];
                let qs = &block[48..176];
                let mut out_idx = b * 256;
                let mut is = 0usize;
                let mut u1 = 1u8;
                let mut u2 = 2u8;
                for chunk in 0..4 {
                    let (sc1, m1) = get_scale_min_k4(is, scales);
                    let (sc2, m2) = get_scale_min_k4(is + 1, scales);
                    let d1 = d * f32::from(sc1);
                    let min1 = dmin * f32::from(m1);
                    let d2 = d * f32::from(sc2);
                    let min2 = dmin * f32::from(m2);
                    let q = &qs[chunk * 32..(chunk + 1) * 32];
                    for l in 0..32 {
                        let hi = if (qh[l] & u1) != 0 { 16 } else { 0 };
                        dst[out_idx] = d1 * f32::from((q[l] & 0x0F) + hi) - min1;
                        out_idx += 1;
                    }
                    for l in 0..32 {
                        let hi = if (qh[l] & u2) != 0 { 16 } else { 0 };
                        dst[out_idx] = d2 * f32::from((q[l] >> 4) + hi) - min2;
                        out_idx += 1;
                    }
                    is += 2;
                    u1 = u1.wrapping_shl(2);
                    u2 = u2.wrapping_shl(2);
                }
            }
        }
        GGML_TYPE_Q6_K => {
            for (b, block) in src.as_chunks::<210>().0.iter().enumerate() {
                let ql = &block[0..128];
                let qh = &block[128..192];
                let scales = &block[192..208];
                let d = decode_f16_le(&block[208..210]);
                for n in 0..2 {
                    let ql_off = n * 64;
                    let qh_off = n * 32;
                    let sc_off = n * 8;
                    let y_off = b * 256 + n * 128;
                    for l in 0..32 {
                        let is = l / 16;
                        let q1 =
                            ((ql[ql_off + l] & 0x0F) | ((qh[qh_off + l] & 0x03) << 4)) as i8 - 32;
                        let q2 = ((ql[ql_off + l + 32] & 0x0F)
                            | (((qh[qh_off + l] >> 2) & 0x03) << 4))
                            as i8
                            - 32;
                        let q3 = ((ql[ql_off + l] >> 4) | (((qh[qh_off + l] >> 4) & 0x03) << 4))
                            as i8
                            - 32;
                        let q4 = ((ql[ql_off + l + 32] >> 4)
                            | (((qh[qh_off + l] >> 6) & 0x03) << 4))
                            as i8
                            - 32;
                        dst[y_off + l] = d * f32::from(scales[sc_off + is] as i8) * f32::from(q1);
                        dst[y_off + l + 32] =
                            d * f32::from(scales[sc_off + is + 2] as i8) * f32::from(q2);
                        dst[y_off + l + 64] =
                            d * f32::from(scales[sc_off + is + 4] as i8) * f32::from(q3);
                        dst[y_off + l + 96] =
                            d * f32::from(scales[sc_off + is + 6] as i8) * f32::from(q4);
                    }
                }
            }
        }
        other => bail!("unsupported GGML quantization type {other} for output head dequantization"),
    }
    Ok(())
}

fn get_scale_min_k4(j: usize, q: &[u8]) -> (u8, u8) {
    if j < 4 {
        (q[j] & 63, q[j + 4] & 63)
    } else {
        (
            (q[j + 4] & 0x0F) | ((q[j - 4] >> 6) << 4),
            (q[j + 4] >> 4) | ((q[j] >> 6) << 4),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn build_synthetic_qwen3_reranker_gguf(path: &Path) {
        let mut out = File::create(path).unwrap();
        let kvs = vec![
            (
                "general.architecture".to_string(),
                GgufValue::String("qwen3".into()),
            ),
            (
                "general.name".to_string(),
                GgufValue::String("Qwen3-Reranker-0.6B".into()),
            ),
            (
                "tokenizer.ggml.tokens".to_string(),
                GgufValue::Array {
                    elem_type: 8,
                    values: vec![
                        GgufValue::String("pad".into()),
                        GgufValue::String("no".into()),
                        GgufValue::String("other".into()),
                        GgufValue::String("yes".into()),
                    ],
                },
            ),
        ];

        // 2 tensors: blk.0.norm (F32, [4]) and output.weight (F16, [4, 4]).
        let norm_bytes: Vec<u8> = [1.0f32, 2.0, 3.0, 4.0]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let head_rows: [[f32; 4]; 4] = [
            [0.0, 0.0, 0.0, 0.0],     // pad (0)
            [-1.0, -2.0, -3.0, -4.0], // no (1)
            [9.0, 9.0, 9.0, 9.0],     // other (2)
            [1.5, 2.5, 3.5, 4.5],     // yes (3)
        ];
        let head_bytes: Vec<u8> = head_rows
            .iter()
            .flatten()
            .flat_map(|&v| f16::from_f32(v).to_le_bytes())
            .collect();

        let t0 = TensorInfo {
            name: "blk.0.norm".into(),
            dims: vec![4],
            ggml_type: GGML_TYPE_F32,
            offset: 0,
        };
        let t1 = TensorInfo {
            name: "output.weight".into(),
            dims: vec![4, 4],
            ggml_type: GGML_TYPE_F16,
            offset: align_up(norm_bytes.len() as u64, DEFAULT_ALIGNMENT),
        };

        out.write_all(GGUF_MAGIC).unwrap();
        out.write_all(&GGUF_VERSION_3.to_le_bytes()).unwrap();
        out.write_all(&2u64.to_le_bytes()).unwrap();
        out.write_all(&(kvs.len() as u64).to_le_bytes()).unwrap();
        for (k, v) in &kvs {
            write_gguf_string(&mut out, k).unwrap();
            out.write_all(&v.type_id().to_le_bytes()).unwrap();
            write_gguf_value(&mut out, v).unwrap();
        }
        write_tensor_info(&mut out, &t0).unwrap();
        write_tensor_info(&mut out, &t1).unwrap();
        let pos = out.stream_position().unwrap();
        let data_start = align_up(pos, DEFAULT_ALIGNMENT);
        write_zeros(&mut out, (data_start - pos) as usize).unwrap();
        out.write_all(&norm_bytes).unwrap();
        write_zeros(&mut out, (t1.offset as usize) - norm_bytes.len()).unwrap();
        out.write_all(&head_bytes).unwrap();
    }

    #[test]
    fn adapts_qwen3_reranker_gguf_to_rank_classifier_format() {
        let dir = std::env::temp_dir().join(format!("memstation-gguf-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("source.gguf");
        let dst = dir.join("adapted.gguf");
        build_synthetic_qwen3_reranker_gguf(&src);

        let rows = prepare_qwen3_reranker_gguf(&src, &dst).unwrap();
        assert_eq!(rows, [3, 1]);

        // Verify output refuses overwrite on existing destination.
        assert!(prepare_qwen3_reranker_gguf(&src, &dst).is_err());

        // Parse output GGUF and verify metadata + FP32 cls.output.weight contents.
        let mut out_file = File::open(&dst).unwrap();
        let parsed = parse_gguf(&mut out_file).unwrap();
        assert_eq!(
            find_kv(&parsed.kvs, "qwen3.pooling_type"),
            Some(&GgufValue::Uint32(GGML_POOLING_TYPE_RANK))
        );
        assert_eq!(
            find_kv(&parsed.kvs, "tokenizer.chat_template.rerank").and_then(GgufValue::as_str),
            Some(QWEN3_RERANK_CHAT_TEMPLATE)
        );
        assert!(parsed.tensors.iter().all(|t| t.name != "output.weight"));
        assert!(parsed.tensors.iter().any(|t| t.name == "blk.0.norm"));

        let cls = parsed
            .tensors
            .iter()
            .find(|t| t.name == "cls.output.weight")
            .expect("cls.output.weight present");
        assert_eq!(cls.dims, vec![4, 2]);
        assert_eq!(cls.ggml_type, GGML_TYPE_F32);

        out_file
            .seek(SeekFrom::Start(parsed.data_offset + cls.offset))
            .unwrap();
        let mut raw = [0u8; 32];
        out_file.read_exact(&mut raw).unwrap();
        let vals: Vec<f32> = raw
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| f32::from_le_bytes(*c))
            .collect();
        assert_eq!(vals, vec![1.5, 2.5, 3.5, 4.5, -1.0, -2.0, -3.0, -4.0]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
