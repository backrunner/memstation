//! Pure-Rust Metal causal transformer runner supporting:
//! - Metal 4.0 NAX W8A8 (`INT8 x INT8 -> INT32 -> BF16`) + W8A16 with exact full-row
//!   orthogonal Hadamard/DHT rotation on M5+ GPUs
//! - Metal 3 `simdgroup_matrix` W8A16 fallback (rotated or generic arbitrary-dimension)
//!   on M1–M4 GPUs
//! - Two-level KV prefix caching (`static_kv` + delta-only `q_tail` KV without duplicating `static_kv`)
//! - Packed 0%-padding Linear/MLP + DP attention bucketing + Final-layer last-token slicing
//! - Single-command-buffer execution from token IDs to final scores or L2-normalized embeddings.

use crate::cache::{
    ATTN_BUCKET_PASS_COST_TOKENS, ATTN_PAD_ALIGN_TOKENS, ByteSized, build_attn_buckets,
};
use crate::error::{MetalError, Result};
use crate::kv_store::{
    KV_GROUP_SIZE, QuantizedDocKv, QuantizedLayerKv, dequantize_i8_to_bf16, quantize_bf16_to_i8,
};
use crate::metal::device::{
    BinaryHeadParams, ComputePass, EmbedParams, FlashAttnParams, GatherParams, GemmParams,
    KvDequantVarlenDocParams, KvPack2Params, L2NormParams, LastTokAttnParams, MetalBuffer,
    MetalContext, NormParams, Pipeline, QPackParams, SwiGluParams, UnpackRotParams,
};
use crate::model_loader::{
    EmbedTableData, ModelConfig, SafetensorsStore, supports_nax_rotation_width,
};
use half::bf16;
use objc2::rc::autoreleasepool;
use parking_lot::Mutex;
use std::sync::Arc;

/// Active compute kernel strategy selected for a loaded model on the current GPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelMode {
    Metal4NaxW8A8,
    Metal3RotatedW8A16,
    Metal3GenericW8A16,
}

impl KernelMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Metal4NaxW8A8 => "metal4_nax_w8a8",
            Self::Metal3RotatedW8A16 => "metal3_rotated_w8a16",
            Self::Metal3GenericW8A16 => "metal3_generic_w8a16",
        }
    }
}

/// GPU-resident compact embedding table (MXFP8 / MLX Affine / BF16).
pub enum GpuEmbedTable {
    Mxfp8 {
        hidden_size: usize,
        group_size: usize,
        weight_u8: MetalBuffer,
        scales_u8: MetalBuffer,
    },
    Affine {
        hidden_size: usize,
        bits: usize,
        group_size: usize,
        weight_bytes: MetalBuffer,
        scales_bf16: MetalBuffer,
        biases_bf16: MetalBuffer,
    },
    Bf16 {
        hidden_size: usize,
        weight_bf16: MetalBuffer,
    },
}

/// Per-layer GPU KV tensors of shape `[H_kv, seq_len, head_dim]` in BF16.
pub struct KvLayerBuffers {
    pub k: MetalBuffer,
    pub v: MetalBuffer,
}

/// Multi-layer KV prefix cache entry (either `static_kv` or delta-only `q_tail` KV).
pub struct KvCachePrefix {
    pub seq_len: usize,
    pub layers: Vec<KvLayerBuffers>,
    total_bytes: usize,
}

impl KvCachePrefix {
    pub fn new(seq_len: usize, layers: Vec<KvLayerBuffers>) -> Self {
        let total_bytes = layers.iter().map(|l| l.k.byte_len() + l.v.byte_len()).sum();
        Self {
            seq_len,
            layers,
            total_bytes,
        }
    }

    /// Quantize all GPU-resident BF16 KV buffers in unified memory into symmetric INT8
    /// group-64 tensors suitable for bounded RAM / NVMe disk persistence.
    pub fn to_quantized_i8(&self, n_kv_heads: usize, head_dim: usize) -> QuantizedDocKv {
        let elems_per_tensor = n_kv_heads * self.seq_len * head_dim;
        let layers = if self.layers.len() >= 8 {
            let n_workers = self.layers.len().min(4);
            let chunk_size = self.layers.len().div_ceil(n_workers);
            std::thread::scope(|s| {
                let mut handles = Vec::with_capacity(n_workers);
                for chunk in self.layers.chunks(chunk_size) {
                    handles.push(s.spawn(move || {
                        let mut out = Vec::with_capacity(chunk.len());
                        for layer in chunk {
                            let k_slice = layer.k.as_slice::<u16>(elems_per_tensor);
                            let v_slice = layer.v.as_slice::<u16>(elems_per_tensor);
                            out.push(QuantizedLayerKv {
                                k: quantize_bf16_to_i8(k_slice, KV_GROUP_SIZE),
                                v: quantize_bf16_to_i8(v_slice, KV_GROUP_SIZE),
                            });
                        }
                        out
                    }));
                }
                let mut all = Vec::with_capacity(self.layers.len());
                for h in handles {
                    all.extend(h.join().expect("KV quantization worker panicked"));
                }
                all
            })
        } else {
            let mut out = Vec::with_capacity(self.layers.len());
            for layer in &self.layers {
                let k_slice = layer.k.as_slice::<u16>(elems_per_tensor);
                let v_slice = layer.v.as_slice::<u16>(elems_per_tensor);
                out.push(QuantizedLayerKv {
                    k: quantize_bf16_to_i8(k_slice, KV_GROUP_SIZE),
                    v: quantize_bf16_to_i8(v_slice, KV_GROUP_SIZE),
                });
            }
            out
        };
        QuantizedDocKv {
            seq_len: self.seq_len,
            n_kv_heads,
            head_dim,
            group_size: KV_GROUP_SIZE,
            layers,
        }
    }

    /// Reconstruct GPU-resident BF16 Metal buffers from a persisted INT8 group-64 snapshot.
    pub fn from_quantized_i8(ctx: &MetalContext, q: &QuantizedDocKv) -> Result<Self> {
        let mut layers = Vec::with_capacity(q.layers.len());
        for layer in &q.layers {
            let k_bf16 = dequantize_i8_to_bf16(&layer.k);
            let v_bf16 = dequantize_i8_to_bf16(&layer.v);
            let k = ctx.buffer_from_slice(&k_bf16)?;
            let v = ctx.buffer_from_slice(&v_bf16)?;
            layers.push(KvLayerBuffers { k, v });
        }
        Ok(Self::new(q.seq_len, layers))
    }
}

impl ByteSized for KvCachePrefix {
    fn byte_size(&self) -> usize {
        self.total_bytes
    }
}

/// GPU-resident weights for a single Transformer block (~1 byte/param in INT8 + FP32 row scales).
struct LayerPlan {
    n_heads: usize,
    n_kv: usize,
    head_dim: usize,
    scale: f32,
    k_off: usize,
    v_off: usize,
    qkv_out: usize,
    gu_out: usize,

    qkv_w: MetalBuffer,
    qkv_s: MetalBuffer,
    o_w: MetalBuffer,
    o_s: MetalBuffer,
    gu_w: MetalBuffer,
    gu_s: MetalBuffer,
    down_w: MetalBuffer,
    down_s: MetalBuffer,

    in_ln_w: MetalBuffer,
    post_ln_w: MetalBuffer,
    has_qn: bool,
    has_kn: bool,
    q_norm_w: MetalBuffer,
    k_norm_w: MetalBuffer,
}

/// Dynamically grown scratch buffers reused across calls to achieve 0 allocations in steady state.
struct ScratchPool {
    tokens: MetalBuffer,
    pos: MetalBuffer,
    last_flat_idx: MetalBuffer,
    pos_last: MetalBuffer,
    h_a: MetalBuffer,
    h_b: MetalBuffer,
    act_q8: MetalBuffer,
    act_sx: MetalBuffer,
    act_bf16: MetalBuffer,
    qkv_out: MetalBuffer,
    q_pack: MetalBuffer,
    k_pack: MetalBuffer,
    v_pack: MetalBuffer,
    sdpa_out: MetalBuffer,
    o_in_q8: MetalBuffer,
    o_in_sx: MetalBuffer,
    o_in_bf16: MetalBuffer,
    o_in_rot_bf16: MetalBuffer,
    attn_out: MetalBuffer,
    gu_out: MetalBuffer,
    mlp_in_q8: MetalBuffer,
    mlp_in_sx: MetalBuffer,
    mlp_in_bf16: MetalBuffer,
    mlp_out: MetalBuffer,
    h_last_a: MetalBuffer,
    h_last_b: MetalBuffer,
    last_act_q8: MetalBuffer,
    last_act_sx: MetalBuffer,
    last_act_bf16: MetalBuffer,
    q_last_raw: MetalBuffer,
    out_last: MetalBuffer,
    out_last_rot: MetalBuffer,
    final_normed: MetalBuffer,
    scalar_out: MetalBuffer,
}

impl ScratchPool {
    fn new(ctx: &MetalContext) -> Result<Self> {
        let b = |sz: usize| ctx.alloc_buffer(sz);
        Ok(Self {
            tokens: b(4096)?,
            pos: b(4096)?,
            last_flat_idx: b(1024)?,
            pos_last: b(1024)?,
            h_a: b(4096)?,
            h_b: b(4096)?,
            act_q8: b(4096)?,
            act_sx: b(1024)?,
            act_bf16: b(4096)?,
            qkv_out: b(4096)?,
            q_pack: b(4096)?,
            k_pack: b(4096)?,
            v_pack: b(4096)?,
            sdpa_out: b(4096)?,
            o_in_q8: b(4096)?,
            o_in_sx: b(1024)?,
            o_in_bf16: b(4096)?,
            o_in_rot_bf16: b(4096)?,
            attn_out: b(4096)?,
            gu_out: b(4096)?,
            mlp_in_q8: b(4096)?,
            mlp_in_sx: b(1024)?,
            mlp_in_bf16: b(4096)?,
            mlp_out: b(4096)?,
            h_last_a: b(4096)?,
            h_last_b: b(4096)?,
            last_act_q8: b(4096)?,
            last_act_sx: b(1024)?,
            last_act_bf16: b(4096)?,
            q_last_raw: b(4096)?,
            out_last: b(4096)?,
            out_last_rot: b(4096)?,
            final_normed: b(4096)?,
            scalar_out: b(4096)?,
        })
    }

    fn ensure_cap(ctx: &MetalContext, buf: &mut MetalBuffer, needed: usize) -> Result<()> {
        if buf.byte_len() < needed {
            let grown = needed.next_power_of_two().max(needed);
            *buf = ctx.alloc_buffer(grown)?;
        }
        Ok(())
    }
}

struct RopeLut {
    cap: usize,
    head_dim: usize,
    rope_theta: f64,
    cos_tab: MetalBuffer,
    sin_tab: MetalBuffer,
}

impl RopeLut {
    fn new(
        ctx: &MetalContext,
        head_dim: usize,
        rope_theta: f64,
        min_positions: usize,
    ) -> Result<Self> {
        let mut cap = 8192usize;
        while cap < min_positions {
            cap *= 2;
        }
        let (cos_tab, sin_tab) = build_rope_tables(ctx, cap, head_dim, rope_theta)?;
        Ok(Self {
            cap,
            head_dim,
            rope_theta,
            cos_tab,
            sin_tab,
        })
    }

    fn ensure(&mut self, ctx: &MetalContext, min_positions: usize) -> Result<()> {
        if self.cap >= min_positions {
            return Ok(());
        }
        let mut cap = self.cap;
        while cap < min_positions {
            cap *= 2;
        }
        let (cos_tab, sin_tab) = build_rope_tables(ctx, cap, self.head_dim, self.rope_theta)?;
        self.cap = cap;
        self.cos_tab = cos_tab;
        self.sin_tab = sin_tab;
        Ok(())
    }
}

fn build_rope_tables(
    ctx: &MetalContext,
    cap: usize,
    head_dim: usize,
    rope_theta: f64,
) -> Result<(MetalBuffer, MetalBuffer)> {
    let half_d = head_dim / 2;
    let mut inv_freq = vec![0.0f64; half_d];
    for (i, slot) in inv_freq.iter_mut().enumerate() {
        *slot = 1.0 / rope_theta.powf((2 * i) as f64 / (head_dim as f64));
    }
    let mut cos_v = vec![0.0f32; cap * half_d];
    let mut sin_v = vec![0.0f32; cap * half_d];
    for pos in 0..cap {
        let pf = pos as f64;
        let base = pos * half_d;
        for i in 0..half_d {
            let ang = pf * inv_freq[i];
            cos_v[base + i] = ang.cos() as f32;
            sin_v[base + i] = ang.sin() as f32;
        }
    }
    Ok((
        ctx.buffer_from_slice(&cos_v)?,
        ctx.buffer_from_slice(&sin_v)?,
    ))
}

struct BucketGpuMeta {
    bsz: usize,
    max_len: usize,
    t_b: usize,
    tok_offset: usize,
    row_offset: usize,
    g_idx: MetalBuffer,
    map_bl: MetalBuffer,
    max_k_per_b: MetalBuffer,
    has_empty_tile: bool,
    q_g_idx: MetalBuffer,
}

/// Core Metal causal transformer runner shared by `RerankEngine` and `EmbeddingEngine`.
pub struct MetalCausalRunner {
    ctx: Arc<MetalContext>,
    pub hidden_size: usize,
    pub intermediate_size: usize,
    pub num_layers: usize,
    pub n_heads: usize,
    pub n_kv_heads: usize,
    pub head_dim: usize,
    pub eps: f32,
    pub kernel_mode: KernelMode,
    can_rotate: bool,

    embed: GpuEmbedTable,
    plans: Vec<LayerPlan>,
    final_norm_w: MetalBuffer,
    rope_lut: Mutex<RopeLut>,
    scratch: Mutex<ScratchPool>,
}

impl MetalCausalRunner {
    /// Load a Hugging Face safetensors causal model onto the Apple Silicon GPU.
    pub fn load(
        ctx: Arc<MetalContext>,
        cfg: &ModelConfig,
        store: &SafetensorsStore,
    ) -> Result<Self> {
        let hidden_size = cfg.hidden_size;
        let intermediate_size = cfg.intermediate_size;
        let num_layers = cfg.num_hidden_layers;
        let n_heads = cfg.num_attention_heads;
        let n_kv_heads = cfg.num_kv_heads();
        let head_dim = cfg.head_dim();
        let eps = cfg.rms_norm_eps;

        if head_dim == 0 || !head_dim.is_multiple_of(64) || head_dim > 256 {
            return Err(MetalError::InvalidConfig(format!(
                "unsupported head_dim {head_dim} (expected 64, 128, or 256)"
            )));
        }
        if n_kv_heads == 0 || !n_heads.is_multiple_of(n_kv_heads) {
            return Err(MetalError::InvalidConfig(format!(
                "invalid GQA head counts: num_attention_heads={n_heads}, num_key_value_heads={n_kv_heads}"
            )));
        }

        let q_out = n_heads * head_dim;
        // Guard rotation strictly to dimensions that have compiled fused RMSNorm,
        // SDPA-unpack, and SwiGLU rotation kernels (preventing panic or mismatched rotation).
        let can_rotate = !cfg.attention_bias
            && head_dim == 128
            && matches!(n_heads, 8 | 16 | 32)
            && matches!(hidden_size, 1024 | 2048 | 2560 | 4096)
            && matches!(q_out, 1024 | 2048 | 4096)
            && matches!(intermediate_size, 3072 | 6144 | 9728 | 12288)
            && supports_nax_rotation_width(hidden_size)
            && supports_nax_rotation_width(q_out)
            && supports_nax_rotation_width(intermediate_size);

        let kernel_mode = if can_rotate && ctx.supports_nax() {
            KernelMode::Metal4NaxW8A8
        } else if can_rotate {
            KernelMode::Metal3RotatedW8A16
        } else {
            KernelMode::Metal3GenericW8A16
        };

        let embed = match store.load_embed_table(cfg)? {
            EmbedTableData::Mxfp8 {
                hidden_size: hs,
                group_size,
                weight_u8,
                scales_u8,
                ..
            } => GpuEmbedTable::Mxfp8 {
                hidden_size: hs,
                group_size,
                weight_u8: ctx.buffer_from_slice(&weight_u8)?,
                scales_u8: ctx.buffer_from_slice(&scales_u8)?,
            },
            EmbedTableData::Affine {
                hidden_size: hs,
                bits,
                group_size,
                weight_u32_bytes,
                scales_bf16,
                biases_bf16,
                ..
            } => GpuEmbedTable::Affine {
                hidden_size: hs,
                bits,
                group_size,
                weight_bytes: ctx.buffer_from_slice(&weight_u32_bytes)?,
                scales_bf16: ctx.buffer_from_slice(&scales_bf16)?,
                biases_bf16: ctx.buffer_from_slice(&biases_bf16)?,
            },
            EmbedTableData::Bf16 {
                hidden_size: hs,
                weight_bf16,
                ..
            } => GpuEmbedTable::Bf16 {
                hidden_size: hs,
                weight_bf16: ctx.buffer_from_slice(&weight_bf16)?,
            },
        };

        let scale = 1.0f32 / (head_dim as f32).sqrt();
        let ones_head: Vec<u16> = vec![bf16::from_f32(1.0).to_bits(); head_dim];
        let mut plans = Vec::with_capacity(num_layers);

        for i in 0..num_layers {
            let pfx = format!("model.layers.{i}");
            let q_name = format!("{pfx}.self_attn.q_proj");
            let k_name = format!("{pfx}.self_attn.k_proj");
            let v_name = format!("{pfx}.self_attn.v_proj");
            let o_name = format!("{pfx}.self_attn.o_proj");
            let g_name = format!("{pfx}.mlp.gate_proj");
            let u_name = format!("{pfx}.mlp.up_proj");
            let d_name = format!("{pfx}.mlp.down_proj");

            let qkv = store.load_linear_concat_i8(&[&q_name, &k_name, &v_name], cfg, can_rotate)?;
            let o_proj = store.load_linear_concat_i8(&[&o_name], cfg, can_rotate)?;
            let gu = store.load_linear_concat_i8(&[&g_name, &u_name], cfg, can_rotate)?;
            let down = store.load_linear_concat_i8(&[&d_name], cfg, can_rotate)?;

            let in_ln = store.load_1d_bf16(&format!("{pfx}.input_layernorm.weight"))?;
            let post_ln = store.load_1d_bf16(&format!("{pfx}.post_attention_layernorm.weight"))?;

            let qn_name = format!("{pfx}.self_attn.q_norm.weight");
            let kn_name = format!("{pfx}.self_attn.k_norm.weight");
            let has_qn = store.contains(&qn_name);
            let has_kn = store.contains(&kn_name);
            let q_norm_v = if has_qn {
                store.load_1d_bf16(&qn_name)?
            } else {
                ones_head.clone()
            };
            let k_norm_v = if has_kn {
                store.load_1d_bf16(&kn_name)?
            } else {
                ones_head.clone()
            };

            let k_off = n_heads * head_dim;
            let v_off = (n_heads + n_kv_heads) * head_dim;

            plans.push(LayerPlan {
                n_heads,
                n_kv: n_kv_heads,
                head_dim,
                scale,
                k_off,
                v_off,
                qkv_out: qkv.rows,
                gu_out: gu.rows,
                qkv_w: ctx.buffer_from_slice(&qkv.weight_i8)?,
                qkv_s: ctx.buffer_from_slice(&qkv.scales_f32)?,
                o_w: ctx.buffer_from_slice(&o_proj.weight_i8)?,
                o_s: ctx.buffer_from_slice(&o_proj.scales_f32)?,
                gu_w: ctx.buffer_from_slice(&gu.weight_i8)?,
                gu_s: ctx.buffer_from_slice(&gu.scales_f32)?,
                down_w: ctx.buffer_from_slice(&down.weight_i8)?,
                down_s: ctx.buffer_from_slice(&down.scales_f32)?,
                in_ln_w: ctx.buffer_from_slice(&in_ln)?,
                post_ln_w: ctx.buffer_from_slice(&post_ln)?,
                has_qn,
                has_kn,
                q_norm_w: ctx.buffer_from_slice(&q_norm_v)?,
                k_norm_w: ctx.buffer_from_slice(&k_norm_v)?,
            });
        }

        let final_norm = store.load_1d_bf16("model.norm.weight")?;
        let final_norm_w = ctx.buffer_from_slice(&final_norm)?;
        let rope_lut = RopeLut::new(&ctx, head_dim, cfg.rope_theta, 8192)?;
        let scratch = ScratchPool::new(&ctx)?;

        Ok(Self {
            ctx,
            hidden_size,
            intermediate_size,
            num_layers,
            n_heads,
            n_kv_heads,
            head_dim,
            eps,
            kernel_mode,
            can_rotate,
            embed,
            plans,
            final_norm_w,
            rope_lut: Mutex::new(rope_lut),
            scratch: Mutex::new(scratch),
        })
    }

    pub fn context(&self) -> &Arc<MetalContext> {
        &self.ctx
    }

    pub fn recommended_pack_limit(&self, max_batch_tokens: usize) -> usize {
        let cap = if self.hidden_size <= 1536 { 8192 } else { 6144 };
        cap.min(max_batch_tokens.max(512))
    }

    /// Prefill a static system prefix (`base_static = None`) or a query delta (`base_static = Some(static_kv)`)
    /// in W8A16 precision, returning ONLY the newly prefilled KV segment `[H_kv, token_ids.len(), head_dim]`
    /// per layer so `QueryPrefixKVCache` never duplicates `static_kv`.
    pub fn prefill_kv_w8a16(
        &self,
        token_ids: &[u32],
        base_static: Option<&KvCachePrefix>,
    ) -> Result<KvCachePrefix> {
        let p_len = token_ids.len();
        if p_len == 0 {
            return Ok(KvCachePrefix::new(0, Vec::new()));
        }
        let p_static = base_static.map(|b| b.seq_len).unwrap_or(0);
        let total_pl = p_static + p_len;

        autoreleasepool(|_| {
            let mut rope = self.rope_lut.lock();
            rope.ensure(&self.ctx, total_pl + 1)?;
            let mut sc = self.scratch.lock();

            let q_dim = self.n_heads * self.head_dim;
            let qkv_dim = self.plans[0].qkv_out;
            let gu_dim = self.plans[0].gu_out;

            ScratchPool::ensure_cap(&self.ctx, &mut sc.tokens, p_len * 4)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.pos, p_len * 4)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.h_a, p_len * self.hidden_size * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.h_b, p_len * self.hidden_size * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.act_bf16, p_len * self.hidden_size * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.qkv_out, p_len * qkv_dim * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.q_pack, p_len * q_dim * 2)?;
            ScratchPool::ensure_cap(
                &self.ctx,
                &mut sc.k_pack,
                total_pl * self.n_kv_heads * self.head_dim * 2,
            )?;
            ScratchPool::ensure_cap(
                &self.ctx,
                &mut sc.v_pack,
                total_pl * self.n_kv_heads * self.head_dim * 2,
            )?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.sdpa_out, p_len * q_dim * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.o_in_bf16, p_len * q_dim * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.o_in_rot_bf16, p_len * q_dim * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.attn_out, p_len * self.hidden_size * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.gu_out, p_len * gu_dim * 2)?;
            ScratchPool::ensure_cap(
                &self.ctx,
                &mut sc.mlp_in_bf16,
                p_len * self.intermediate_size * 2,
            )?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.mlp_out, p_len * self.hidden_size * 2)?;

            let ids_i32: Vec<i32> = token_ids.iter().map(|&id| id as i32).collect();
            let pos_i32: Vec<i32> = (p_static..total_pl).map(|x| x as i32).collect();
            let g_idx_i32: Vec<i32> = (0..p_len).map(|x| x as i32).collect();
            sc.tokens.write_slice(&ids_i32);
            sc.pos.write_slice(&pos_i32);
            let g_idx_buf = self.ctx.buffer_from_slice(&g_idx_i32)?;

            // Allocate dedicated delta KV output buffers per layer.
            let kv_bytes = self.n_kv_heads * p_len * self.head_dim * 2;
            let mut out_layers = Vec::with_capacity(self.num_layers);
            for _ in 0..self.num_layers {
                out_layers.push(KvLayerBuffers {
                    k: self.ctx.alloc_buffer(kv_bytes)?,
                    v: self.ctx.alloc_buffer(kv_bytes)?,
                });
            }

            let pass = self.ctx.begin_pass()?;
            self.encode_embed(&pass, &sc.tokens, &sc.h_a, p_len);
            self.encode_add_rmsnorm_bf16(
                &pass,
                &sc.h_a,
                &self.ctx.dummy_buf,
                &self.plans[0].in_ln_w,
                &sc.h_a,
                &sc.act_bf16,
                p_len,
                false,
            );

            let last_idx = self.num_layers - 1;
            for (idx, pl) in self.plans.iter().enumerate() {
                let (k_st, v_st) = match base_static {
                    Some(st) if idx < st.layers.len() => (&st.layers[idx].k, &st.layers[idx].v),
                    _ => (&self.ctx.dummy_buf, &self.ctx.dummy_buf),
                };

                self.encode_linear_w8a16(
                    &pass,
                    &sc.act_bf16,
                    &pl.qkv_w,
                    0,
                    &pl.qkv_s,
                    0,
                    &sc.qkv_out,
                    p_len,
                    self.hidden_size,
                    pl.qkv_out,
                );

                let q_sg = pl.n_heads.min(8);
                let qp = QPackParams {
                    bsz: 1,
                    seq_l: p_len as u32,
                    h_q: pl.n_heads as u32,
                    head_dim: pl.head_dim as u32,
                    in_stride: pl.qkv_out as u32,
                    has_norm: u32::from(pl.has_qn),
                    sg_per_tg: q_sg as u32,
                    eps: self.eps,
                };
                pass.dispatch_tg(
                    &self.ctx.core.q_norm_rope_pack,
                    &[
                        &sc.qkv_out,
                        &pl.q_norm_w,
                        &g_idx_buf,
                        &sc.pos,
                        &rope.cos_tab,
                        &rope.sin_tab,
                        &sc.q_pack,
                    ],
                    Some(&qp),
                    (pl.n_heads.div_ceil(q_sg), p_len, 1),
                    (q_sg * 32, 1, 1),
                );

                let kv_sg = pl.n_kv.min(4);
                let kvp = KvPack2Params {
                    bsz: 1,
                    seq_l: p_len as u32,
                    p_static: p_static as u32,
                    p_qtail: 0,
                    h_kv: pl.n_kv as u32,
                    head_dim: pl.head_dim as u32,
                    in_stride: pl.qkv_out as u32,
                    k_off: pl.k_off as u32,
                    v_off: pl.v_off as u32,
                    has_norm: u32::from(pl.has_kn),
                    sg_per_tg: kv_sg as u32,
                    write_delta: 1,
                    eps: self.eps,
                };
                pass.dispatch_tg(
                    &self.ctx.core.kv_norm_rope_pack_2level,
                    &[
                        &sc.qkv_out,
                        &pl.k_norm_w,
                        k_st,
                        v_st,
                        &self.ctx.dummy_buf,
                        &self.ctx.dummy_buf,
                        &g_idx_buf,
                        &sc.pos,
                        &rope.cos_tab,
                        &rope.sin_tab,
                        &sc.k_pack,
                        &sc.v_pack,
                        &out_layers[idx].k,
                        &out_layers[idx].v,
                    ],
                    Some(&kvp),
                    (pl.n_kv.div_ceil(kv_sg), total_pl, 1),
                    (kv_sg * 32, 1, 1),
                );

                if idx == last_idx {
                    break;
                }

                self.encode_flash_attn_causal(
                    &pass,
                    &sc.q_pack,
                    &sc.k_pack,
                    &sc.v_pack,
                    &sc.sdpa_out,
                    None,
                    1,
                    pl.n_heads,
                    pl.n_kv,
                    p_len,
                    total_pl,
                    p_static,
                    pl.head_dim,
                    pl.scale,
                );

                let up = UnpackRotParams {
                    t_b: p_len as u32,
                    seq_l: p_len as u32,
                    h_q: pl.n_heads as u32,
                    head_dim: pl.head_dim as u32,
                    out_tok_offset: 0,
                };
                pass.dispatch_threads(
                    &self.ctx.core.unpack_sdpa_vec4,
                    &[&sc.sdpa_out, &g_idx_buf, &sc.o_in_bf16],
                    Some(&up),
                    (q_dim / 4, p_len, 1),
                    (256.min(q_dim / 4), 1, 1),
                );

                let o_in = if self.can_rotate {
                    self.encode_rot_bf16_pow2(
                        &pass,
                        &sc.o_in_bf16,
                        &sc.o_in_rot_bf16,
                        p_len,
                        q_dim,
                    );
                    &sc.o_in_rot_bf16
                } else {
                    &sc.o_in_bf16
                };

                self.encode_linear_w8a16(
                    &pass,
                    o_in,
                    &pl.o_w,
                    0,
                    &pl.o_s,
                    0,
                    &sc.attn_out,
                    p_len,
                    q_dim,
                    self.hidden_size,
                );

                self.encode_add_rmsnorm_bf16(
                    &pass,
                    &sc.h_a,
                    &sc.attn_out,
                    &pl.post_ln_w,
                    &sc.h_b,
                    &sc.act_bf16,
                    p_len,
                    true,
                );

                self.encode_linear_w8a16(
                    &pass,
                    &sc.act_bf16,
                    &pl.gu_w,
                    0,
                    &pl.gu_s,
                    0,
                    &sc.gu_out,
                    p_len,
                    self.hidden_size,
                    pl.gu_out,
                );

                self.encode_swiglu_bf16(&pass, &sc.gu_out, &sc.mlp_in_bf16, p_len);

                self.encode_linear_w8a16(
                    &pass,
                    &sc.mlp_in_bf16,
                    &pl.down_w,
                    0,
                    &pl.down_s,
                    0,
                    &sc.mlp_out,
                    p_len,
                    self.intermediate_size,
                    self.hidden_size,
                );

                self.encode_add_rmsnorm_bf16(
                    &pass,
                    &sc.h_b,
                    &sc.mlp_out,
                    &self.plans[idx + 1].in_ln_w,
                    &sc.h_a,
                    &sc.act_bf16,
                    p_len,
                    true,
                );
            }

            pass.commit_and_wait()?;
            Ok(KvCachePrefix::new(p_len, out_layers))
        })
    }

    /// Run a batch of cached Document-First documents (`B` heterogeneous-length INT8 group-64
    /// `QuantizedDocKv` entries sharing the same `static_kv` and `query_suffix_ids`) through the
    /// Transformer and 2-row FP32 binary classifier head in ONE SINGLE Metal command buffer.
    ///
    /// - All linear projections execute as ONE packed GEMM of `M = B * query_suffix_ids.len()`
    ///   rows (hitting Metal 4 NAX W8A8 whenever `M >= 32`), sweeping model weights ONCE for the
    ///   entire batch instead of `B` serial `B=1` sweeps.
    /// - `kv_dequant_i8_pack_varlen_doc` dequantizes per-doc INT8 g64 KV directly on GPU into
    ///   `k_pack`/`v_pack` alongside `static_kv` and the freshly projected `query_suffix` K/V.
    /// - `flash_attn_causal_varlen_*` (layers `0..L-2`) and `flash_attn_last_tok_bf16` (layer
    ///   `L-1`) attend over each document's exact `p_static + doc_len[b] + q_idx + 1` keys.
    pub fn forward_batched_doc_first_probs(
        &self,
        doc_kvs: &[&QuantizedDocKv],
        query_suffix_ids: &[u32],
        static_kv: Option<&KvCachePrefix>,
        cls_weight: &MetalBuffer,
    ) -> Result<Vec<f64>> {
        if doc_kvs.is_empty() {
            return Ok(Vec::new());
        }
        if query_suffix_ids.is_empty() {
            return Err(MetalError::InvalidConfig(
                "query_suffix_ids must not be empty".to_string(),
            ));
        }

        let bsz = doc_kvs.len();
        let l_q = query_suffix_ids.len();
        let t_total = bsz * l_q;
        let p_static = static_kv.map(|s| s.seq_len).unwrap_or(0);
        let group_size = doc_kvs[0].group_size.max(1);
        let q_dim = self.n_heads * self.head_dim;
        let kv_dim = self.n_kv_heads * self.head_dim;

        let mut doc_lens_i32 = Vec::with_capacity(bsz);
        let mut prefix_lens_i32 = Vec::with_capacity(bsz);
        let mut max_k_per_b_i32 = Vec::with_capacity(bsz);
        let mut doc_q_offs_u32 = Vec::with_capacity(bsz);
        let mut doc_s_offs_u32 = Vec::with_capacity(bsz);
        let mut max_doc_len = 0usize;
        let mut layer_q_elems = 0usize;
        let mut layer_s_elems = 0usize;

        for (b, dkv) in doc_kvs.iter().enumerate() {
            if dkv.layers.len() != self.num_layers
                || dkv.n_kv_heads != self.n_kv_heads
                || dkv.head_dim != self.head_dim
                || dkv.group_size != group_size
            {
                return Err(MetalError::InvalidConfig(format!(
                    "doc_kv[{b}] shape/config mismatch (layers={}, h_kv={}, head_dim={}, gs={})",
                    dkv.layers.len(),
                    dkv.n_kv_heads,
                    dkv.head_dim,
                    dkv.group_size
                )));
            }
            let d_len = dkv.seq_len;
            let q_elems = d_len * kv_dim;
            let s_elems = q_elems.div_ceil(group_size);
            for (l_idx, layer) in dkv.layers.iter().enumerate() {
                if layer.k.quants.len() != q_elems
                    || layer.v.quants.len() != q_elems
                    || layer.k.scales.len() != s_elems
                    || layer.v.scales.len() != s_elems
                {
                    return Err(MetalError::InvalidConfig(format!(
                        "doc_kv[{b}].layers[{l_idx}] tensor length mismatch"
                    )));
                }
            }
            max_doc_len = max_doc_len.max(d_len);
            doc_lens_i32.push(d_len as i32);
            prefix_lens_i32.push((p_static + d_len) as i32);
            max_k_per_b_i32.push((p_static + d_len + l_q - 1) as i32);
            doc_q_offs_u32.push(layer_q_elems as u32);
            doc_s_offs_u32.push(layer_s_elems as u32);
            layer_q_elems += q_elems;
            layer_s_elems += s_elems;
        }

        let max_l_k = p_static + max_doc_len + l_q;
        let layer_q_stride = layer_q_elems.max(1).div_ceil(16) * 16;
        let layer_s_stride = layer_s_elems.max(1).div_ceil(4) * 4;

        let mut flat_ids = Vec::with_capacity(t_total);
        let mut pos_list = Vec::with_capacity(t_total);
        let mut last_flat_indices = Vec::with_capacity(bsz);
        let mut pos_last_list = Vec::with_capacity(bsz);
        let g_idx_full: Vec<i32> = (0..t_total as i32).collect();
        let q_g_idx_last: Vec<i32> = (0..bsz as i32).collect();

        for (b, &d_len_i32) in doc_lens_i32.iter().enumerate() {
            let d_len = d_len_i32 as usize;
            let pref = p_static + d_len;
            for &id in query_suffix_ids {
                flat_ids.push(id as i32);
            }
            for l in 0..l_q {
                pos_list.push((pref + l) as i32);
            }
            last_flat_indices.push((b * l_q + l_q - 1) as i32);
            pos_last_list.push((pref + l_q - 1) as i32);
        }

        let use_w8a16 = self.kernel_mode != KernelMode::Metal4NaxW8A8 || t_total < 32;

        autoreleasepool(|_| {
            // Allocate 4 transient unified-memory INT8+scale flat buffers across all layers
            // and populate them in parallel directly from cached QuantizedDocKv (zero BF16 CPU work).
            let mut doc_k_q = self.ctx.alloc_buffer(self.num_layers * layer_q_stride)?;
            let mut doc_v_q = self.ctx.alloc_buffer(self.num_layers * layer_q_stride)?;
            let mut doc_k_s = self
                .ctx
                .alloc_buffer(self.num_layers * layer_s_stride * 4)?;
            let mut doc_v_s = self
                .ctx
                .alloc_buffer(self.num_layers * layer_s_stride * 4)?;

            if layer_q_elems > 0 {
                let kq_all = doc_k_q.as_mut_slice::<i8>(self.num_layers * layer_q_stride);
                let vq_all = doc_v_q.as_mut_slice::<i8>(self.num_layers * layer_q_stride);
                let ks_all = doc_k_s.as_mut_slice::<f32>(self.num_layers * layer_s_stride);
                let vs_all = doc_v_s.as_mut_slice::<f32>(self.num_layers * layer_s_stride);

                let n_workers = self.num_layers.min(4);
                let layers_per_worker = self.num_layers.div_ceil(n_workers);
                let q_offs_ref = &doc_q_offs_u32;
                let s_offs_ref = &doc_s_offs_u32;

                std::thread::scope(|s| {
                    for (w_idx, (((kq_c, vq_c), ks_c), vs_c)) in kq_all
                        .chunks_mut(layers_per_worker * layer_q_stride)
                        .zip(vq_all.chunks_mut(layers_per_worker * layer_q_stride))
                        .zip(ks_all.chunks_mut(layers_per_worker * layer_s_stride))
                        .zip(vs_all.chunks_mut(layers_per_worker * layer_s_stride))
                        .enumerate()
                    {
                        let layer_start = w_idx * layers_per_worker;
                        s.spawn(move || {
                            let n_local = kq_c.len() / layer_q_stride;
                            for local_l in 0..n_local {
                                let layer_idx = layer_start + local_l;
                                let q_base = local_l * layer_q_stride;
                                let s_base = local_l * layer_s_stride;
                                for (b, dkv) in doc_kvs.iter().enumerate() {
                                    let qo = q_base + q_offs_ref[b] as usize;
                                    let so = s_base + s_offs_ref[b] as usize;
                                    let lkv = &dkv.layers[layer_idx];
                                    kq_c[qo..qo + lkv.k.quants.len()]
                                        .copy_from_slice(&lkv.k.quants);
                                    vq_c[qo..qo + lkv.v.quants.len()]
                                        .copy_from_slice(&lkv.v.quants);
                                    ks_c[so..so + lkv.k.scales.len()]
                                        .copy_from_slice(&lkv.k.scales);
                                    vs_c[so..so + lkv.v.scales.len()]
                                        .copy_from_slice(&lkv.v.scales);
                                }
                            }
                        });
                    }
                });
            }

            let doc_lens_buf = self.ctx.buffer_from_slice(&doc_lens_i32)?;
            let prefix_lens_buf = self.ctx.buffer_from_slice(&prefix_lens_i32)?;
            let max_k_per_b_buf = self.ctx.buffer_from_slice(&max_k_per_b_i32)?;
            let doc_q_offs_buf = self.ctx.buffer_from_slice(&doc_q_offs_u32)?;
            let doc_s_offs_buf = self.ctx.buffer_from_slice(&doc_s_offs_u32)?;
            let g_idx_buf = self.ctx.buffer_from_slice(&g_idx_full)?;
            let q_g_idx_last_buf = self.ctx.buffer_from_slice(&q_g_idx_last)?;

            let mut rope = self.rope_lut.lock();
            rope.ensure(&self.ctx, max_l_k + 1)?;
            let mut sc = self.scratch.lock();

            let qkv_dim = self.plans[0].qkv_out;
            let gu_dim = self.plans[0].gu_out;

            ScratchPool::ensure_cap(&self.ctx, &mut sc.tokens, t_total * 4)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.pos, t_total * 4)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.last_flat_idx, bsz * 4)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.pos_last, bsz * 4)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.h_a, t_total * self.hidden_size * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.h_b, t_total * self.hidden_size * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.act_q8, t_total * self.hidden_size)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.act_sx, t_total * 4)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.act_bf16, t_total * self.hidden_size * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.qkv_out, t_total * qkv_dim * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.q_pack, t_total * q_dim * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.k_pack, bsz * max_l_k * kv_dim * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.v_pack, bsz * max_l_k * kv_dim * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.sdpa_out, t_total * q_dim * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.o_in_q8, t_total * q_dim)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.o_in_sx, t_total * 4)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.o_in_bf16, t_total * q_dim * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.o_in_rot_bf16, t_total * q_dim * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.attn_out, t_total * self.hidden_size * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.gu_out, t_total * gu_dim * 2)?;
            ScratchPool::ensure_cap(
                &self.ctx,
                &mut sc.mlp_in_q8,
                t_total * self.intermediate_size,
            )?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.mlp_in_sx, t_total * 4)?;
            ScratchPool::ensure_cap(
                &self.ctx,
                &mut sc.mlp_in_bf16,
                t_total * self.intermediate_size * 2,
            )?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.mlp_out, t_total * self.hidden_size * 2)?;

            ScratchPool::ensure_cap(&self.ctx, &mut sc.h_last_a, bsz * self.hidden_size * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.h_last_b, bsz * self.hidden_size * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.last_act_q8, bsz * self.hidden_size)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.last_act_sx, bsz * 4)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.last_act_bf16, bsz * self.hidden_size * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.q_last_raw, bsz * q_dim * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.out_last, bsz * q_dim * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.out_last_rot, bsz * q_dim * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.final_normed, bsz * self.hidden_size * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.scalar_out, bsz * 4)?;

            sc.tokens.write_slice(&flat_ids);
            sc.pos.write_slice(&pos_list);
            sc.last_flat_idx.write_slice(&last_flat_indices);
            sc.pos_last.write_slice(&pos_last_list);

            let pass = self.ctx.begin_pass()?;
            self.encode_embed(&pass, &sc.tokens, &sc.h_a, t_total);

            if use_w8a16 {
                self.encode_add_rmsnorm_bf16(
                    &pass,
                    &sc.h_a,
                    &self.ctx.dummy_buf,
                    &self.plans[0].in_ln_w,
                    &sc.h_a,
                    &sc.act_bf16,
                    t_total,
                    false,
                );
                for idx in 0..(self.num_layers - 1) {
                    let pl = &self.plans[idx];
                    let (k_st, v_st) = layer_kv_or_dummy(static_kv, idx, &self.ctx.dummy_buf);

                    self.encode_linear_w8a16(
                        &pass,
                        &sc.act_bf16,
                        &pl.qkv_w,
                        0,
                        &pl.qkv_s,
                        0,
                        &sc.qkv_out,
                        t_total,
                        self.hidden_size,
                        pl.qkv_out,
                    );

                    self.encode_varlen_doc_qkv_and_attn(
                        &pass,
                        pl,
                        &sc.qkv_out,
                        k_st,
                        v_st,
                        &doc_k_q,
                        &doc_k_s,
                        &doc_v_q,
                        &doc_v_s,
                        idx * layer_q_stride,
                        idx * layer_s_stride * 4,
                        &doc_lens_buf,
                        &doc_q_offs_buf,
                        &doc_s_offs_buf,
                        &prefix_lens_buf,
                        &g_idx_buf,
                        &sc.pos,
                        &rope,
                        bsz,
                        l_q,
                        p_static,
                        max_l_k,
                        group_size,
                        &sc.q_pack,
                        &sc.k_pack,
                        &sc.v_pack,
                        &sc.sdpa_out,
                    );

                    let up = UnpackRotParams {
                        t_b: t_total as u32,
                        seq_l: l_q as u32,
                        h_q: pl.n_heads as u32,
                        head_dim: pl.head_dim as u32,
                        out_tok_offset: 0,
                    };
                    pass.dispatch_threads(
                        &self.ctx.core.unpack_sdpa_vec4,
                        &[&sc.sdpa_out, &g_idx_buf, &sc.o_in_bf16],
                        Some(&up),
                        (q_dim / 4, t_total, 1),
                        (256.min(q_dim / 4), 1, 1),
                    );

                    let o_in = if self.can_rotate {
                        self.encode_rot_bf16_pow2(
                            &pass,
                            &sc.o_in_bf16,
                            &sc.o_in_rot_bf16,
                            t_total,
                            q_dim,
                        );
                        &sc.o_in_rot_bf16
                    } else {
                        &sc.o_in_bf16
                    };

                    self.encode_linear_w8a16(
                        &pass,
                        o_in,
                        &pl.o_w,
                        0,
                        &pl.o_s,
                        0,
                        &sc.attn_out,
                        t_total,
                        q_dim,
                        self.hidden_size,
                    );
                    self.encode_add_rmsnorm_bf16(
                        &pass,
                        &sc.h_a,
                        &sc.attn_out,
                        &pl.post_ln_w,
                        &sc.h_b,
                        &sc.act_bf16,
                        t_total,
                        true,
                    );
                    self.encode_linear_w8a16(
                        &pass,
                        &sc.act_bf16,
                        &pl.gu_w,
                        0,
                        &pl.gu_s,
                        0,
                        &sc.gu_out,
                        t_total,
                        self.hidden_size,
                        pl.gu_out,
                    );
                    self.encode_swiglu_bf16(&pass, &sc.gu_out, &sc.mlp_in_bf16, t_total);
                    self.encode_linear_w8a16(
                        &pass,
                        &sc.mlp_in_bf16,
                        &pl.down_w,
                        0,
                        &pl.down_s,
                        0,
                        &sc.mlp_out,
                        t_total,
                        self.intermediate_size,
                        self.hidden_size,
                    );
                    self.encode_add_rmsnorm_bf16(
                        &pass,
                        &sc.h_b,
                        &sc.mlp_out,
                        &self.plans[idx + 1].in_ln_w,
                        &sc.h_a,
                        &sc.act_bf16,
                        t_total,
                        true,
                    );
                }

                // Final layer sliced K/V (full T) and Q (only bsz last tokens).
                let pl = &self.plans[self.num_layers - 1];
                let kv_out_rows = 2 * kv_dim;
                self.encode_linear_w8a16(
                    &pass,
                    &sc.act_bf16,
                    &pl.qkv_w,
                    pl.k_off * self.hidden_size,
                    &pl.qkv_s,
                    pl.k_off * 4,
                    &sc.qkv_out,
                    t_total,
                    self.hidden_size,
                    kv_out_rows,
                );
                let gp = GatherParams {
                    n_rows: bsz as u32,
                    cols: self.hidden_size as u32,
                };
                pass.dispatch_threads(
                    &self.ctx.core.gather_rows_bf16,
                    &[&sc.h_a, &sc.last_flat_idx, &sc.h_last_a],
                    Some(&gp),
                    (self.hidden_size, bsz, 1),
                    (256.min(self.hidden_size), 1, 1),
                );
                pass.dispatch_threads(
                    &self.ctx.core.gather_rows_bf16,
                    &[&sc.act_bf16, &sc.last_flat_idx, &sc.last_act_bf16],
                    Some(&gp),
                    (self.hidden_size, bsz, 1),
                    (256.min(self.hidden_size), 1, 1),
                );
                self.encode_linear_w8a16(
                    &pass,
                    &sc.last_act_bf16,
                    &pl.qkv_w,
                    0,
                    &pl.qkv_s,
                    0,
                    &sc.q_last_raw,
                    bsz,
                    self.hidden_size,
                    q_dim,
                );
            } else {
                // Full Metal 4 NAX W8A8 path across ALL B cached documents in ONE sweep!
                self.encode_add_rmsnorm_rot_q8(
                    &pass,
                    &sc.h_a,
                    &self.ctx.dummy_buf,
                    &self.plans[0].in_ln_w,
                    &sc.h_a,
                    &sc.act_q8,
                    &sc.act_sx,
                    t_total,
                    false,
                );
                for idx in 0..(self.num_layers - 1) {
                    let pl = &self.plans[idx];
                    let (k_st, v_st) = layer_kv_or_dummy(static_kv, idx, &self.ctx.dummy_buf);

                    self.encode_linear_w8a8(
                        &pass,
                        &sc.act_q8,
                        &sc.act_sx,
                        &pl.qkv_w,
                        0,
                        &pl.qkv_s,
                        0,
                        &sc.qkv_out,
                        t_total,
                        self.hidden_size,
                        pl.qkv_out,
                    );

                    self.encode_varlen_doc_qkv_and_attn(
                        &pass,
                        pl,
                        &sc.qkv_out,
                        k_st,
                        v_st,
                        &doc_k_q,
                        &doc_k_s,
                        &doc_v_q,
                        &doc_v_s,
                        idx * layer_q_stride,
                        idx * layer_s_stride * 4,
                        &doc_lens_buf,
                        &doc_q_offs_buf,
                        &doc_s_offs_buf,
                        &prefix_lens_buf,
                        &g_idx_buf,
                        &sc.pos,
                        &rope,
                        bsz,
                        l_q,
                        p_static,
                        max_l_k,
                        group_size,
                        &sc.q_pack,
                        &sc.k_pack,
                        &sc.v_pack,
                        &sc.sdpa_out,
                    );

                    self.encode_sdpa_unpack_rot_q8_flat(
                        &pass,
                        &sc.sdpa_out,
                        &g_idx_buf,
                        &sc.o_in_q8,
                        &sc.o_in_sx,
                        t_total,
                        l_q,
                        pl.n_heads,
                    );

                    self.encode_linear_w8a8(
                        &pass,
                        &sc.o_in_q8,
                        &sc.o_in_sx,
                        &pl.o_w,
                        0,
                        &pl.o_s,
                        0,
                        &sc.attn_out,
                        t_total,
                        q_dim,
                        self.hidden_size,
                    );
                    self.encode_add_rmsnorm_rot_q8(
                        &pass,
                        &sc.h_a,
                        &sc.attn_out,
                        &pl.post_ln_w,
                        &sc.h_b,
                        &sc.act_q8,
                        &sc.act_sx,
                        t_total,
                        true,
                    );
                    self.encode_linear_w8a8(
                        &pass,
                        &sc.act_q8,
                        &sc.act_sx,
                        &pl.gu_w,
                        0,
                        &pl.gu_s,
                        0,
                        &sc.gu_out,
                        t_total,
                        self.hidden_size,
                        pl.gu_out,
                    );
                    self.encode_swiglu_rot_q8(
                        &pass,
                        &sc.gu_out,
                        &sc.mlp_in_q8,
                        &sc.mlp_in_sx,
                        t_total,
                    );
                    self.encode_linear_w8a8(
                        &pass,
                        &sc.mlp_in_q8,
                        &sc.mlp_in_sx,
                        &pl.down_w,
                        0,
                        &pl.down_s,
                        0,
                        &sc.mlp_out,
                        t_total,
                        self.intermediate_size,
                        self.hidden_size,
                    );
                    self.encode_add_rmsnorm_rot_q8(
                        &pass,
                        &sc.h_b,
                        &sc.mlp_out,
                        &self.plans[idx + 1].in_ln_w,
                        &sc.h_a,
                        &sc.act_q8,
                        &sc.act_sx,
                        t_total,
                        true,
                    );
                }

                // Final layer sliced K/V (full T) and Q (only bsz last tokens).
                let pl = &self.plans[self.num_layers - 1];
                let kv_out_rows = 2 * kv_dim;
                self.encode_linear_w8a8(
                    &pass,
                    &sc.act_q8,
                    &sc.act_sx,
                    &pl.qkv_w,
                    pl.k_off * self.hidden_size,
                    &pl.qkv_s,
                    pl.k_off * 4,
                    &sc.qkv_out,
                    t_total,
                    self.hidden_size,
                    kv_out_rows,
                );
                let gp = GatherParams {
                    n_rows: bsz as u32,
                    cols: self.hidden_size as u32,
                };
                pass.dispatch_threads(
                    &self.ctx.core.gather_rows_bf16,
                    &[&sc.h_a, &sc.last_flat_idx, &sc.h_last_a],
                    Some(&gp),
                    (self.hidden_size, bsz, 1),
                    (256.min(self.hidden_size), 1, 1),
                );
                pass.dispatch_threads(
                    &self.ctx.core.gather_rows_i8_sx,
                    &[
                        &sc.act_q8,
                        &sc.act_sx,
                        &sc.last_flat_idx,
                        &sc.last_act_q8,
                        &sc.last_act_sx,
                    ],
                    Some(&gp),
                    (self.hidden_size, bsz, 1),
                    (256.min(self.hidden_size), 1, 1),
                );
                self.encode_linear_w8a8(
                    &pass,
                    &sc.last_act_q8,
                    &sc.last_act_sx,
                    &pl.qkv_w,
                    0,
                    &pl.qkv_s,
                    0,
                    &sc.q_last_raw,
                    bsz,
                    self.hidden_size,
                    q_dim,
                );
            }

            // Final layer single-query last-token GQA SDPA + W8A16 o_proj + MLP + final RMSNorm + Binary Head.
            let last_idx = self.num_layers - 1;
            let pl = &self.plans[last_idx];
            let (k_st, v_st) = layer_kv_or_dummy(static_kv, last_idx, &self.ctx.dummy_buf);

            let q_sg = pl.n_heads.min(8);
            let qp = QPackParams {
                bsz: bsz as u32,
                seq_l: 1,
                h_q: pl.n_heads as u32,
                head_dim: pl.head_dim as u32,
                in_stride: q_dim as u32,
                has_norm: u32::from(pl.has_qn),
                sg_per_tg: q_sg as u32,
                eps: self.eps,
            };
            pass.dispatch_tg(
                &self.ctx.core.q_norm_rope_pack,
                &[
                    &sc.q_last_raw,
                    &pl.q_norm_w,
                    &q_g_idx_last_buf,
                    &sc.pos_last,
                    &rope.cos_tab,
                    &rope.sin_tab,
                    &sc.q_pack,
                ],
                Some(&qp),
                (pl.n_heads.div_ceil(q_sg), 1, bsz),
                (q_sg * 32, 1, 1),
            );

            let kv_sg = pl.n_kv.min(4);
            let kvp = KvDequantVarlenDocParams {
                bsz: bsz as u32,
                seq_l: l_q as u32,
                p_static: p_static as u32,
                max_l_k: max_l_k as u32,
                h_kv: pl.n_kv as u32,
                head_dim: pl.head_dim as u32,
                group_size: group_size as u32,
                in_stride: (2 * kv_dim) as u32,
                k_off: 0,
                v_off: kv_dim as u32,
                has_norm: u32::from(pl.has_kn),
                sg_per_tg: kv_sg as u32,
                eps: self.eps,
            };
            pass.dispatch_tg_with_offsets(
                &self.ctx.core.kv_dequant_i8_pack_varlen_doc,
                &[
                    (&sc.qkv_out, 0),
                    (&pl.k_norm_w, 0),
                    (k_st, 0),
                    (v_st, 0),
                    (&doc_k_q, last_idx * layer_q_stride),
                    (&doc_k_s, last_idx * layer_s_stride * 4),
                    (&doc_v_q, last_idx * layer_q_stride),
                    (&doc_v_s, last_idx * layer_s_stride * 4),
                    (&doc_lens_buf, 0),
                    (&doc_q_offs_buf, 0),
                    (&doc_s_offs_buf, 0),
                    (&sc.pos, 0),
                    (&rope.cos_tab, 0),
                    (&rope.sin_tab, 0),
                    (&sc.k_pack, 0),
                    (&sc.v_pack, 0),
                ],
                Some(&kvp),
                (pl.n_kv.div_ceil(kv_sg), max_l_k, bsz),
                (kv_sg * 32, 1, 1),
            );

            let ltp = LastTokAttnParams {
                bsz: bsz as u32,
                h_q: pl.n_heads as u32,
                h_kv: pl.n_kv as u32,
                l_k: max_l_k as u32,
                head_dim: pl.head_dim as u32,
                out_row_offset: 0,
                scale: pl.scale,
            };
            pass.dispatch_tg(
                &self.ctx.core.flash_attn_last_tok_bf16,
                &[
                    &sc.q_pack,
                    &sc.k_pack,
                    &sc.v_pack,
                    &max_k_per_b_buf,
                    &sc.out_last,
                ],
                Some(&ltp),
                (pl.n_heads, bsz, 1),
                (128, 1, 1),
            );

            let o_last_in = if self.can_rotate {
                self.encode_rot_bf16_pow2(&pass, &sc.out_last, &sc.out_last_rot, bsz, q_dim);
                &sc.out_last_rot
            } else {
                &sc.out_last
            };
            self.encode_linear_w8a16(
                &pass,
                o_last_in,
                &pl.o_w,
                0,
                &pl.o_s,
                0,
                &sc.attn_out,
                bsz,
                q_dim,
                self.hidden_size,
            );
            self.encode_add_rmsnorm_bf16(
                &pass,
                &sc.h_last_a,
                &sc.attn_out,
                &pl.post_ln_w,
                &sc.h_last_b,
                &sc.last_act_bf16,
                bsz,
                true,
            );
            self.encode_linear_w8a16(
                &pass,
                &sc.last_act_bf16,
                &pl.gu_w,
                0,
                &pl.gu_s,
                0,
                &sc.gu_out,
                bsz,
                self.hidden_size,
                pl.gu_out,
            );
            self.encode_swiglu_bf16(&pass, &sc.gu_out, &sc.mlp_in_bf16, bsz);
            self.encode_linear_w8a16(
                &pass,
                &sc.mlp_in_bf16,
                &pl.down_w,
                0,
                &pl.down_s,
                0,
                &sc.mlp_out,
                bsz,
                self.intermediate_size,
                self.hidden_size,
            );

            let fnp = NormParams {
                t_len: bsz as u32,
                d_model: self.hidden_size as u32,
                eps: self.eps,
                has_res: 1,
            };
            pass.dispatch_tg(
                &self.ctx.core.add_rmsnorm_final_bf16,
                &[
                    &sc.h_last_b,
                    &sc.mlp_out,
                    &self.final_norm_w,
                    &sc.final_normed,
                ],
                Some(&fnp),
                (bsz, 1, 1),
                (256, 1, 1),
            );

            let bhp = BinaryHeadParams {
                n_rows: bsz as u32,
                hidden_size: self.hidden_size as u32,
            };
            pass.dispatch_tg(
                &self.ctx.core.binary_head_sigmoid_f32,
                &[&sc.final_normed, cls_weight, &sc.scalar_out],
                Some(&bhp),
                (bsz, 1, 1),
                (256, 1, 1),
            );

            pass.commit_and_wait()?;
            // Keep transient GPU buffers alive strictly until after command buffer completion.
            drop((
                doc_k_q,
                doc_v_q,
                doc_k_s,
                doc_v_s,
                doc_lens_buf,
                prefix_lens_buf,
                max_k_per_b_buf,
                doc_q_offs_buf,
                doc_s_offs_buf,
                g_idx_buf,
                q_g_idx_last_buf,
            ));

            let probs_f32 = sc.scalar_out.as_slice::<f32>(bsz);
            Ok(probs_f32
                .iter()
                .map(|&v| {
                    let f = v as f64;
                    if f.is_finite() {
                        f.clamp(0.0, 1.0)
                    } else {
                        0.0
                    }
                })
                .collect())
        })
    }

    /// Run a packed chunk of documents through the Transformer and apply the 2-row
    /// FP32 binary classifier head + sigmoid in a SINGLE GPU command buffer.
    pub fn forward_chunk_rerank_probs(
        &self,
        chunk: &[(usize, Vec<u32>)],
        static_kv: Option<&KvCachePrefix>,
        delta_kv: Option<&KvCachePrefix>,
        cls_weight: &MetalBuffer,
        max_bucket_docs: usize,
        max_bucket_tokens: usize,
    ) -> Result<(Vec<usize>, Vec<f64>)> {
        let total_toks: usize = chunk.iter().map(|(_, s)| s.len()).sum();
        let use_w8a16 = self.kernel_mode != KernelMode::Metal4NaxW8A8 || total_toks < 32;
        self.run_chunk_with_tail(
            chunk,
            static_kv,
            delta_kv,
            max_bucket_docs,
            max_bucket_tokens,
            use_w8a16,
            TailOp::BinaryHead(cls_weight),
        )
        .map(|(uids, tail)| match tail {
            TailResult::Probs(p) => (uids, p),
            TailResult::Embeddings(_) => unreachable!(),
        })
    }

    /// Run a packed chunk of causal embedding sequences through the Transformer,
    /// slice the final token of each sequence, truncate to `target_dims` (Matryoshka),
    /// and apply FP32 L2 normalization in a SINGLE GPU command buffer.
    pub fn forward_chunk_embeddings(
        &self,
        chunk: &[(usize, Vec<u32>)],
        static_kv: Option<&KvCachePrefix>,
        target_dims: usize,
        max_bucket_docs: usize,
        max_bucket_tokens: usize,
    ) -> Result<(Vec<usize>, Vec<Vec<f32>>)> {
        let total_toks: usize = chunk.iter().map(|(_, s)| s.len()).sum();
        let use_w8a16 = self.kernel_mode != KernelMode::Metal4NaxW8A8 || total_toks < 64;
        let dims = if target_dims == 0 || target_dims > self.hidden_size {
            self.hidden_size
        } else {
            target_dims
        };
        self.run_chunk_with_tail(
            chunk,
            static_kv,
            None,
            max_bucket_docs,
            max_bucket_tokens,
            use_w8a16,
            TailOp::L2Normalize(dims),
        )
        .map(|(uids, tail)| match tail {
            TailResult::Embeddings(e) => (uids, e),
            TailResult::Probs(_) => unreachable!(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn run_chunk_with_tail(
        &self,
        chunk: &[(usize, Vec<u32>)],
        static_kv: Option<&KvCachePrefix>,
        delta_kv: Option<&KvCachePrefix>,
        max_bucket_docs: usize,
        max_bucket_tokens: usize,
        use_w8a16: bool,
        tail_op: TailOp<'_>,
    ) -> Result<(Vec<usize>, TailResult)> {
        if chunk.is_empty() {
            return Ok((
                Vec::new(),
                match tail_op {
                    TailOp::BinaryHead(_) => TailResult::Probs(Vec::new()),
                    TailOp::L2Normalize(_) => TailResult::Embeddings(Vec::new()),
                },
            ));
        }

        let p_static = static_kv.map(|s| s.seq_len).unwrap_or(0);
        let p_qtail = delta_kv.map(|d| d.seq_len).unwrap_or(0);
        let prefix_len = p_static + p_qtail;

        let buckets = build_attn_buckets(
            chunk,
            ATTN_BUCKET_PASS_COST_TOKENS,
            max_bucket_docs,
            max_bucket_tokens,
        );

        let mut flat_ids: Vec<i32> = Vec::new();
        let mut pos_list: Vec<i32> = Vec::new();
        let mut last_flat_indices: Vec<i32> = Vec::new();
        let mut pos_last_list: Vec<i32> = Vec::new();
        let mut all_uids: Vec<usize> = Vec::with_capacity(chunk.len());
        let mut bucket_metas: Vec<BucketGpuMeta> = Vec::with_capacity(buckets.len());

        let mut tok_offset = 0usize;
        let mut row_offset = 0usize;
        let mut max_pos_seen = prefix_len;
        let mut max_q_pack_elems = 0usize;
        let mut max_kv_pack_elems = 0usize;

        let q_dim = self.n_heads * self.head_dim;
        let kv_dim = self.n_kv_heads * self.head_dim;

        for bucket in &buckets {
            let raw_max = bucket.iter().map(|(_, s)| s.len()).max().unwrap_or(1);
            let max_len = raw_max.div_ceil(ATTN_PAD_ALIGN_TOKENS) * ATTN_PAD_ALIGN_TOKENS;
            let bsz = bucket.len();

            let mut gather_rows = Vec::with_capacity(bsz * max_len);
            let mut map_bl = Vec::new();
            let mut max_k_per_b = Vec::with_capacity(bsz);
            let mut has_empty_tile = false;
            let mut q_g_idx = Vec::with_capacity(bsz);

            let bucket_tok_start = tok_offset;
            let bucket_row_start = row_offset;

            for (b_idx, (uid, seq)) in bucket.iter().enumerate() {
                let slen = seq.len();
                let start = tok_offset;
                for &id in seq {
                    flat_ids.push(id as i32);
                }
                for p in prefix_len..(prefix_len + slen) {
                    pos_list.push(p as i32);
                }
                if prefix_len + slen > max_pos_seen {
                    max_pos_seen = prefix_len + slen;
                }
                for s in start..(start + slen) {
                    gather_rows.push(s as i32);
                }
                gather_rows.resize(gather_rows.len() + (max_len - slen), -1);

                let base_b = b_idx * max_len;
                for l in 0..slen {
                    map_bl.push((base_b + l) as i32);
                }
                // Skip bounds work unless at least one whole group of eight query rows is padding.
                has_empty_tile |= slen.div_ceil(8) < max_len.div_ceil(8);
                max_k_per_b.push((prefix_len + slen - 1) as i32);
                last_flat_indices.push((start + slen - 1) as i32);
                pos_last_list.push((prefix_len + slen - 1) as i32);
                q_g_idx.push(row_offset as i32);

                all_uids.push(*uid);
                tok_offset += slen;
                row_offset += 1;
            }

            let t_b = map_bl.len();
            max_q_pack_elems = max_q_pack_elems.max(bsz * max_len * q_dim);
            max_kv_pack_elems = max_kv_pack_elems.max(bsz * (prefix_len + max_len) * kv_dim);

            bucket_metas.push(BucketGpuMeta {
                bsz,
                max_len,
                t_b,
                tok_offset: bucket_tok_start,
                row_offset: bucket_row_start,
                g_idx: self.ctx.buffer_from_slice(&gather_rows)?,
                map_bl: self.ctx.buffer_from_slice(&map_bl)?,
                max_k_per_b: self.ctx.buffer_from_slice(&max_k_per_b)?,
                has_empty_tile,
                q_g_idx: self.ctx.buffer_from_slice(&q_g_idx)?,
            });
        }

        let t_total = flat_ids.len();
        let n_docs = all_uids.len();

        autoreleasepool(|_| {
            let mut rope = self.rope_lut.lock();
            rope.ensure(&self.ctx, max_pos_seen + 1)?;
            let mut sc = self.scratch.lock();

            let qkv_dim = self.plans[0].qkv_out;
            let gu_dim = self.plans[0].gu_out;

            ScratchPool::ensure_cap(&self.ctx, &mut sc.tokens, t_total * 4)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.pos, t_total * 4)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.last_flat_idx, n_docs * 4)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.pos_last, n_docs * 4)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.h_a, t_total * self.hidden_size * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.h_b, t_total * self.hidden_size * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.act_q8, t_total * self.hidden_size)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.act_sx, t_total * 4)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.act_bf16, t_total * self.hidden_size * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.qkv_out, t_total * qkv_dim * 2)?;
            ScratchPool::ensure_cap(
                &self.ctx,
                &mut sc.q_pack,
                max_q_pack_elems.max(n_docs * q_dim) * 2,
            )?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.k_pack, max_kv_pack_elems * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.v_pack, max_kv_pack_elems * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.sdpa_out, max_q_pack_elems * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.o_in_q8, t_total * q_dim)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.o_in_sx, t_total * 4)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.o_in_bf16, t_total * q_dim * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.o_in_rot_bf16, t_total * q_dim * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.attn_out, t_total * self.hidden_size * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.gu_out, t_total * gu_dim * 2)?;
            ScratchPool::ensure_cap(
                &self.ctx,
                &mut sc.mlp_in_q8,
                t_total * self.intermediate_size,
            )?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.mlp_in_sx, t_total * 4)?;
            ScratchPool::ensure_cap(
                &self.ctx,
                &mut sc.mlp_in_bf16,
                t_total * self.intermediate_size * 2,
            )?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.mlp_out, t_total * self.hidden_size * 2)?;

            ScratchPool::ensure_cap(&self.ctx, &mut sc.h_last_a, n_docs * self.hidden_size * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.h_last_b, n_docs * self.hidden_size * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.last_act_q8, n_docs * self.hidden_size)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.last_act_sx, n_docs * 4)?;
            ScratchPool::ensure_cap(
                &self.ctx,
                &mut sc.last_act_bf16,
                n_docs * self.hidden_size * 2,
            )?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.q_last_raw, n_docs * q_dim * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.out_last, n_docs * q_dim * 2)?;
            ScratchPool::ensure_cap(&self.ctx, &mut sc.out_last_rot, n_docs * q_dim * 2)?;
            ScratchPool::ensure_cap(
                &self.ctx,
                &mut sc.final_normed,
                n_docs * self.hidden_size * 2,
            )?;

            let scalar_bytes = match tail_op {
                TailOp::BinaryHead(_) => n_docs * 4,
                TailOp::L2Normalize(dims) => n_docs * dims * 4,
            };
            ScratchPool::ensure_cap(&self.ctx, &mut sc.scalar_out, scalar_bytes)?;

            sc.tokens.write_slice(&flat_ids);
            sc.pos.write_slice(&pos_list);
            sc.last_flat_idx.write_slice(&last_flat_indices);
            sc.pos_last.write_slice(&pos_last_list);

            let pass = self.ctx.begin_pass()?;
            self.encode_embed(&pass, &sc.tokens, &sc.h_a, t_total);

            if use_w8a16 {
                self.encode_add_rmsnorm_bf16(
                    &pass,
                    &sc.h_a,
                    &self.ctx.dummy_buf,
                    &self.plans[0].in_ln_w,
                    &sc.h_a,
                    &sc.act_bf16,
                    t_total,
                    false,
                );
                for idx in 0..(self.num_layers - 1) {
                    let pl = &self.plans[idx];
                    let (k_st, v_st) = layer_kv_or_dummy(static_kv, idx, &self.ctx.dummy_buf);
                    let (k_qt, v_qt) = layer_kv_or_dummy(delta_kv, idx, &self.ctx.dummy_buf);

                    self.encode_linear_w8a16(
                        &pass,
                        &sc.act_bf16,
                        &pl.qkv_w,
                        0,
                        &pl.qkv_s,
                        0,
                        &sc.qkv_out,
                        t_total,
                        self.hidden_size,
                        pl.qkv_out,
                    );

                    for bm in &bucket_metas {
                        self.encode_bucket_qkv_and_attn(
                            &pass,
                            pl,
                            &sc.qkv_out,
                            k_st,
                            v_st,
                            k_qt,
                            v_qt,
                            p_static,
                            p_qtail,
                            bm,
                            &sc.pos,
                            &rope,
                            &sc.q_pack,
                            &sc.k_pack,
                            &sc.v_pack,
                            &sc.sdpa_out,
                        );
                        let up = UnpackRotParams {
                            t_b: bm.t_b as u32,
                            seq_l: bm.max_len as u32,
                            h_q: pl.n_heads as u32,
                            head_dim: pl.head_dim as u32,
                            out_tok_offset: bm.tok_offset as u32,
                        };
                        pass.dispatch_threads(
                            &self.ctx.core.unpack_sdpa_vec4,
                            &[&sc.sdpa_out, &bm.map_bl, &sc.o_in_bf16],
                            Some(&up),
                            (q_dim / 4, bm.t_b, 1),
                            (256.min(q_dim / 4), 1, 1),
                        );
                    }

                    let o_in = if self.can_rotate {
                        self.encode_rot_bf16_pow2(
                            &pass,
                            &sc.o_in_bf16,
                            &sc.o_in_rot_bf16,
                            t_total,
                            q_dim,
                        );
                        &sc.o_in_rot_bf16
                    } else {
                        &sc.o_in_bf16
                    };

                    self.encode_linear_w8a16(
                        &pass,
                        o_in,
                        &pl.o_w,
                        0,
                        &pl.o_s,
                        0,
                        &sc.attn_out,
                        t_total,
                        q_dim,
                        self.hidden_size,
                    );
                    self.encode_add_rmsnorm_bf16(
                        &pass,
                        &sc.h_a,
                        &sc.attn_out,
                        &pl.post_ln_w,
                        &sc.h_b,
                        &sc.act_bf16,
                        t_total,
                        true,
                    );
                    self.encode_linear_w8a16(
                        &pass,
                        &sc.act_bf16,
                        &pl.gu_w,
                        0,
                        &pl.gu_s,
                        0,
                        &sc.gu_out,
                        t_total,
                        self.hidden_size,
                        pl.gu_out,
                    );
                    self.encode_swiglu_bf16(&pass, &sc.gu_out, &sc.mlp_in_bf16, t_total);
                    self.encode_linear_w8a16(
                        &pass,
                        &sc.mlp_in_bf16,
                        &pl.down_w,
                        0,
                        &pl.down_s,
                        0,
                        &sc.mlp_out,
                        t_total,
                        self.intermediate_size,
                        self.hidden_size,
                    );
                    self.encode_add_rmsnorm_bf16(
                        &pass,
                        &sc.h_b,
                        &sc.mlp_out,
                        &self.plans[idx + 1].in_ln_w,
                        &sc.h_a,
                        &sc.act_bf16,
                        t_total,
                        true,
                    );
                }

                // Final layer sliced K/V (full T) and Q (only N last tokens).
                let pl = &self.plans[self.num_layers - 1];
                let kv_out_rows = 2 * kv_dim;
                self.encode_linear_w8a16(
                    &pass,
                    &sc.act_bf16,
                    &pl.qkv_w,
                    pl.k_off * self.hidden_size,
                    &pl.qkv_s,
                    pl.k_off * 4,
                    &sc.qkv_out,
                    t_total,
                    self.hidden_size,
                    kv_out_rows,
                );
                let gp = GatherParams {
                    n_rows: n_docs as u32,
                    cols: self.hidden_size as u32,
                };
                pass.dispatch_threads(
                    &self.ctx.core.gather_rows_bf16,
                    &[&sc.h_a, &sc.last_flat_idx, &sc.h_last_a],
                    Some(&gp),
                    (self.hidden_size, n_docs, 1),
                    (256.min(self.hidden_size), 1, 1),
                );
                pass.dispatch_threads(
                    &self.ctx.core.gather_rows_bf16,
                    &[&sc.act_bf16, &sc.last_flat_idx, &sc.last_act_bf16],
                    Some(&gp),
                    (self.hidden_size, n_docs, 1),
                    (256.min(self.hidden_size), 1, 1),
                );
                self.encode_linear_w8a16(
                    &pass,
                    &sc.last_act_bf16,
                    &pl.qkv_w,
                    0,
                    &pl.qkv_s,
                    0,
                    &sc.q_last_raw,
                    n_docs,
                    self.hidden_size,
                    q_dim,
                );
            } else {
                // Full Metal 4 NAX W8A8 path for layers 0..num_layers-1 + final layer KV/Q!
                self.encode_add_rmsnorm_rot_q8(
                    &pass,
                    &sc.h_a,
                    &self.ctx.dummy_buf,
                    &self.plans[0].in_ln_w,
                    &sc.h_a,
                    &sc.act_q8,
                    &sc.act_sx,
                    t_total,
                    false,
                );
                for idx in 0..(self.num_layers - 1) {
                    let pl = &self.plans[idx];
                    let (k_st, v_st) = layer_kv_or_dummy(static_kv, idx, &self.ctx.dummy_buf);
                    let (k_qt, v_qt) = layer_kv_or_dummy(delta_kv, idx, &self.ctx.dummy_buf);

                    self.encode_linear_w8a8(
                        &pass,
                        &sc.act_q8,
                        &sc.act_sx,
                        &pl.qkv_w,
                        0,
                        &pl.qkv_s,
                        0,
                        &sc.qkv_out,
                        t_total,
                        self.hidden_size,
                        pl.qkv_out,
                    );

                    for bm in &bucket_metas {
                        self.encode_bucket_qkv_and_attn(
                            &pass,
                            pl,
                            &sc.qkv_out,
                            k_st,
                            v_st,
                            k_qt,
                            v_qt,
                            p_static,
                            p_qtail,
                            bm,
                            &sc.pos,
                            &rope,
                            &sc.q_pack,
                            &sc.k_pack,
                            &sc.v_pack,
                            &sc.sdpa_out,
                        );
                        self.encode_sdpa_unpack_rot_q8(
                            &pass,
                            &sc.sdpa_out,
                            &bm.map_bl,
                            &sc.o_in_q8,
                            &sc.o_in_sx,
                            bm,
                            pl.n_heads,
                        );
                    }

                    self.encode_linear_w8a8(
                        &pass,
                        &sc.o_in_q8,
                        &sc.o_in_sx,
                        &pl.o_w,
                        0,
                        &pl.o_s,
                        0,
                        &sc.attn_out,
                        t_total,
                        q_dim,
                        self.hidden_size,
                    );
                    self.encode_add_rmsnorm_rot_q8(
                        &pass,
                        &sc.h_a,
                        &sc.attn_out,
                        &pl.post_ln_w,
                        &sc.h_b,
                        &sc.act_q8,
                        &sc.act_sx,
                        t_total,
                        true,
                    );
                    self.encode_linear_w8a8(
                        &pass,
                        &sc.act_q8,
                        &sc.act_sx,
                        &pl.gu_w,
                        0,
                        &pl.gu_s,
                        0,
                        &sc.gu_out,
                        t_total,
                        self.hidden_size,
                        pl.gu_out,
                    );
                    self.encode_swiglu_rot_q8(
                        &pass,
                        &sc.gu_out,
                        &sc.mlp_in_q8,
                        &sc.mlp_in_sx,
                        t_total,
                    );
                    self.encode_linear_w8a8(
                        &pass,
                        &sc.mlp_in_q8,
                        &sc.mlp_in_sx,
                        &pl.down_w,
                        0,
                        &pl.down_s,
                        0,
                        &sc.mlp_out,
                        t_total,
                        self.intermediate_size,
                        self.hidden_size,
                    );
                    self.encode_add_rmsnorm_rot_q8(
                        &pass,
                        &sc.h_b,
                        &sc.mlp_out,
                        &self.plans[idx + 1].in_ln_w,
                        &sc.h_a,
                        &sc.act_q8,
                        &sc.act_sx,
                        t_total,
                        true,
                    );
                }

                // Final layer sliced K/V (full T) and Q (only N last tokens).
                let pl = &self.plans[self.num_layers - 1];
                let kv_out_rows = 2 * kv_dim;
                self.encode_linear_w8a8(
                    &pass,
                    &sc.act_q8,
                    &sc.act_sx,
                    &pl.qkv_w,
                    pl.k_off * self.hidden_size,
                    &pl.qkv_s,
                    pl.k_off * 4,
                    &sc.qkv_out,
                    t_total,
                    self.hidden_size,
                    kv_out_rows,
                );
                let gp = GatherParams {
                    n_rows: n_docs as u32,
                    cols: self.hidden_size as u32,
                };
                pass.dispatch_threads(
                    &self.ctx.core.gather_rows_bf16,
                    &[&sc.h_a, &sc.last_flat_idx, &sc.h_last_a],
                    Some(&gp),
                    (self.hidden_size, n_docs, 1),
                    (256.min(self.hidden_size), 1, 1),
                );
                pass.dispatch_threads(
                    &self.ctx.core.gather_rows_i8_sx,
                    &[
                        &sc.act_q8,
                        &sc.act_sx,
                        &sc.last_flat_idx,
                        &sc.last_act_q8,
                        &sc.last_act_sx,
                    ],
                    Some(&gp),
                    (self.hidden_size, n_docs, 1),
                    (256.min(self.hidden_size), 1, 1),
                );
                self.encode_linear_w8a8(
                    &pass,
                    &sc.last_act_q8,
                    &sc.last_act_sx,
                    &pl.qkv_w,
                    0,
                    &pl.qkv_s,
                    0,
                    &sc.q_last_raw,
                    n_docs,
                    self.hidden_size,
                    q_dim,
                );
            }

            // Final layer single-query last-token GQA SDPA + W8A16 o_proj + MLP + final RMSNorm.
            let last_idx = self.num_layers - 1;
            let pl = &self.plans[last_idx];
            let (k_st, v_st) = layer_kv_or_dummy(static_kv, last_idx, &self.ctx.dummy_buf);
            let (k_qt, v_qt) = layer_kv_or_dummy(delta_kv, last_idx, &self.ctx.dummy_buf);

            for bm in &bucket_metas {
                let q_sg = pl.n_heads.min(8);
                let qp = QPackParams {
                    bsz: bm.bsz as u32,
                    seq_l: 1,
                    h_q: pl.n_heads as u32,
                    head_dim: pl.head_dim as u32,
                    in_stride: q_dim as u32,
                    has_norm: u32::from(pl.has_qn),
                    sg_per_tg: q_sg as u32,
                    eps: self.eps,
                };
                pass.dispatch_tg(
                    &self.ctx.core.q_norm_rope_pack,
                    &[
                        &sc.q_last_raw,
                        &pl.q_norm_w,
                        &bm.q_g_idx,
                        &sc.pos_last,
                        &rope.cos_tab,
                        &rope.sin_tab,
                        &sc.q_pack,
                    ],
                    Some(&qp),
                    (pl.n_heads.div_ceil(q_sg), 1, bm.bsz),
                    (q_sg * 32, 1, 1),
                );

                let kv_sg = pl.n_kv.min(4);
                let total_pl = prefix_len + bm.max_len;
                let kvp = KvPack2Params {
                    bsz: bm.bsz as u32,
                    seq_l: bm.max_len as u32,
                    p_static: p_static as u32,
                    p_qtail: p_qtail as u32,
                    h_kv: pl.n_kv as u32,
                    head_dim: pl.head_dim as u32,
                    in_stride: (2 * kv_dim) as u32,
                    k_off: 0,
                    v_off: kv_dim as u32,
                    has_norm: u32::from(pl.has_kn),
                    sg_per_tg: kv_sg as u32,
                    write_delta: 0,
                    eps: self.eps,
                };
                pass.dispatch_tg(
                    &self.ctx.core.kv_norm_rope_pack_2level,
                    &[
                        &sc.qkv_out,
                        &pl.k_norm_w,
                        k_st,
                        v_st,
                        k_qt,
                        v_qt,
                        &bm.g_idx,
                        &sc.pos,
                        &rope.cos_tab,
                        &rope.sin_tab,
                        &sc.k_pack,
                        &sc.v_pack,
                        &self.ctx.dummy_buf,
                        &self.ctx.dummy_buf,
                    ],
                    Some(&kvp),
                    (pl.n_kv.div_ceil(kv_sg), total_pl, bm.bsz),
                    (kv_sg * 32, 1, 1),
                );

                let ltp = LastTokAttnParams {
                    bsz: bm.bsz as u32,
                    h_q: pl.n_heads as u32,
                    h_kv: pl.n_kv as u32,
                    l_k: total_pl as u32,
                    head_dim: pl.head_dim as u32,
                    out_row_offset: bm.row_offset as u32,
                    scale: pl.scale,
                };
                pass.dispatch_tg(
                    &self.ctx.core.flash_attn_last_tok_bf16,
                    &[
                        &sc.q_pack,
                        &sc.k_pack,
                        &sc.v_pack,
                        &bm.max_k_per_b,
                        &sc.out_last,
                    ],
                    Some(&ltp),
                    (pl.n_heads, bm.bsz, 1),
                    (128, 1, 1),
                );
            }

            let o_last_in = if self.can_rotate {
                self.encode_rot_bf16_pow2(&pass, &sc.out_last, &sc.out_last_rot, n_docs, q_dim);
                &sc.out_last_rot
            } else {
                &sc.out_last
            };
            self.encode_linear_w8a16(
                &pass,
                o_last_in,
                &pl.o_w,
                0,
                &pl.o_s,
                0,
                &sc.attn_out,
                n_docs,
                q_dim,
                self.hidden_size,
            );
            self.encode_add_rmsnorm_bf16(
                &pass,
                &sc.h_last_a,
                &sc.attn_out,
                &pl.post_ln_w,
                &sc.h_last_b,
                &sc.last_act_bf16,
                n_docs,
                true,
            );
            self.encode_linear_w8a16(
                &pass,
                &sc.last_act_bf16,
                &pl.gu_w,
                0,
                &pl.gu_s,
                0,
                &sc.gu_out,
                n_docs,
                self.hidden_size,
                pl.gu_out,
            );
            self.encode_swiglu_bf16(&pass, &sc.gu_out, &sc.mlp_in_bf16, n_docs);
            self.encode_linear_w8a16(
                &pass,
                &sc.mlp_in_bf16,
                &pl.down_w,
                0,
                &pl.down_s,
                0,
                &sc.mlp_out,
                n_docs,
                self.intermediate_size,
                self.hidden_size,
            );

            let fnp = NormParams {
                t_len: n_docs as u32,
                d_model: self.hidden_size as u32,
                eps: self.eps,
                has_res: 1,
            };
            pass.dispatch_tg(
                &self.ctx.core.add_rmsnorm_final_bf16,
                &[
                    &sc.h_last_b,
                    &sc.mlp_out,
                    &self.final_norm_w,
                    &sc.final_normed,
                ],
                Some(&fnp),
                (n_docs, 1, 1),
                (256, 1, 1),
            );

            match tail_op {
                TailOp::BinaryHead(cls_w) => {
                    let bhp = BinaryHeadParams {
                        n_rows: n_docs as u32,
                        hidden_size: self.hidden_size as u32,
                    };
                    pass.dispatch_tg(
                        &self.ctx.core.binary_head_sigmoid_f32,
                        &[&sc.final_normed, cls_w, &sc.scalar_out],
                        Some(&bhp),
                        (n_docs, 1, 1),
                        (256, 1, 1),
                    );
                }
                TailOp::L2Normalize(target_dims) => {
                    let l2p = L2NormParams {
                        n_rows: n_docs as u32,
                        hidden_size: self.hidden_size as u32,
                        target_dims: target_dims as u32,
                    };
                    pass.dispatch_tg(
                        &self.ctx.core.l2_normalize_f32,
                        &[&sc.final_normed, &sc.scalar_out],
                        Some(&l2p),
                        (n_docs, 1, 1),
                        (256, 1, 1),
                    );
                }
            }

            // Single commit & wait for the ENTIRE Transformer forward pass + head!
            pass.commit_and_wait()?;
            // Keep bucket_metas alive strictly until after commit_and_wait finishes.
            drop(bucket_metas);

            let tail_result = match tail_op {
                TailOp::BinaryHead(_) => {
                    let probs_f32 = sc.scalar_out.as_slice::<f32>(n_docs);
                    let probs: Vec<f64> = probs_f32
                        .iter()
                        .map(|&v| {
                            let f = v as f64;
                            if f.is_finite() {
                                f.clamp(0.0, 1.0)
                            } else {
                                0.0
                            }
                        })
                        .collect();
                    TailResult::Probs(probs)
                }
                TailOp::L2Normalize(target_dims) => {
                    let raw = sc.scalar_out.as_slice::<f32>(n_docs * target_dims);
                    let mut out = Vec::with_capacity(n_docs);
                    for r in 0..n_docs {
                        out.push(raw[r * target_dims..(r + 1) * target_dims].to_vec());
                    }
                    TailResult::Embeddings(out)
                }
            };

            Ok((all_uids, tail_result))
        })
    }

    // -----------------------------------------------------------------------
    // Private kernel dispatch helpers
    // -----------------------------------------------------------------------

    fn encode_embed(
        &self,
        pass: &ComputePass,
        tokens: &MetalBuffer,
        out: &MetalBuffer,
        t_len: usize,
    ) {
        match &self.embed {
            GpuEmbedTable::Mxfp8 {
                hidden_size,
                group_size,
                weight_u8,
                scales_u8,
            } => {
                let ep = EmbedParams {
                    t_len: t_len as u32,
                    hidden_size: *hidden_size as u32,
                    group_size: *group_size as u32,
                    bits: 8,
                };
                pass.dispatch_threads(
                    &self.ctx.core.embed_mxfp8,
                    &[tokens, weight_u8, scales_u8, out],
                    Some(&ep),
                    (*hidden_size, t_len, 1),
                    (256.min(*hidden_size), 1, 1),
                );
            }
            GpuEmbedTable::Affine {
                hidden_size,
                bits,
                group_size,
                weight_bytes,
                scales_bf16,
                biases_bf16,
            } => {
                let ep = EmbedParams {
                    t_len: t_len as u32,
                    hidden_size: *hidden_size as u32,
                    group_size: *group_size as u32,
                    bits: *bits as u32,
                };
                pass.dispatch_threads(
                    &self.ctx.core.embed_affine,
                    &[tokens, weight_bytes, scales_bf16, biases_bf16, out],
                    Some(&ep),
                    (*hidden_size, t_len, 1),
                    (256.min(*hidden_size), 1, 1),
                );
            }
            GpuEmbedTable::Bf16 {
                hidden_size,
                weight_bf16,
            } => {
                let ep = EmbedParams {
                    t_len: t_len as u32,
                    hidden_size: *hidden_size as u32,
                    group_size: 1,
                    bits: 16,
                };
                pass.dispatch_threads(
                    &self.ctx.core.embed_bf16,
                    &[tokens, weight_bf16, out],
                    Some(&ep),
                    (*hidden_size, t_len, 1),
                    (256.min(*hidden_size), 1, 1),
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_add_rmsnorm_rot_q8(
        &self,
        pass: &ComputePass,
        x: &MetalBuffer,
        res: &MetalBuffer,
        weight: &MetalBuffer,
        h_out: &MetalBuffer,
        q_out: &MetalBuffer,
        sx: &MetalBuffer,
        t_len: usize,
        has_res: bool,
    ) {
        let p = NormParams {
            t_len: t_len as u32,
            d_model: self.hidden_size as u32,
            eps: self.eps,
            has_res: u32::from(has_res),
        };
        let pipe: &Pipeline = match self.hidden_size {
            1024 => &self.ctx.core.add_rmsnorm_rot_q8_1024,
            2048 => &self.ctx.core.add_rmsnorm_rot_q8_2048,
            2560 => &self.ctx.core.add_rmsnorm_rot_q8_2560,
            4096 => &self.ctx.core.add_rmsnorm_rot_q8_4096,
            other => panic!("unexpected hidden_size {other} for rotated Q8 norm"),
        };
        pass.dispatch_tg(
            pipe,
            &[x, res, weight, h_out, q_out, sx],
            Some(&p),
            (t_len, 1, 1),
            (256, 1, 1),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_add_rmsnorm_bf16(
        &self,
        pass: &ComputePass,
        x: &MetalBuffer,
        res: &MetalBuffer,
        weight: &MetalBuffer,
        h_out: &MetalBuffer,
        r_out: &MetalBuffer,
        t_len: usize,
        has_res: bool,
    ) {
        let p = NormParams {
            t_len: t_len as u32,
            d_model: self.hidden_size as u32,
            eps: self.eps,
            has_res: u32::from(has_res),
        };
        let pipe: &Pipeline = if self.can_rotate {
            match self.hidden_size {
                1024 => &self.ctx.core.add_rmsnorm_rot_bf16_1024,
                2048 => &self.ctx.core.add_rmsnorm_rot_bf16_2048,
                2560 => &self.ctx.core.add_rmsnorm_rot_bf16_2560,
                4096 => &self.ctx.core.add_rmsnorm_rot_bf16_4096,
                _ => &self.ctx.core.add_rmsnorm_generic_bf16,
            }
        } else {
            &self.ctx.core.add_rmsnorm_generic_bf16
        };
        pass.dispatch_tg(
            pipe,
            &[x, res, weight, h_out, r_out],
            Some(&p),
            (t_len, 1, 1),
            (256, 1, 1),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_sdpa_unpack_rot_q8(
        &self,
        pass: &ComputePass,
        ob: &MetalBuffer,
        map_bl: &MetalBuffer,
        q_out: &MetalBuffer,
        sx: &MetalBuffer,
        bm: &BucketGpuMeta,
        h_q: usize,
    ) {
        let up = UnpackRotParams {
            t_b: bm.t_b as u32,
            seq_l: bm.max_len as u32,
            h_q: h_q as u32,
            head_dim: 128,
            out_tok_offset: bm.tok_offset as u32,
        };
        let pipe = match h_q {
            8 => &self.ctx.core.sdpa_unpack_rot_q8_8,
            16 => &self.ctx.core.sdpa_unpack_rot_q8_16,
            32 => &self.ctx.core.sdpa_unpack_rot_q8_32,
            other => panic!("unexpected H_Q={other} for sdpa_unpack_rot_q8"),
        };
        pass.dispatch_tg(
            pipe,
            &[ob, map_bl, q_out, sx],
            Some(&up),
            (bm.t_b, 1, 1),
            (256, 1, 1),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_sdpa_unpack_rot_q8_flat(
        &self,
        pass: &ComputePass,
        ob: &MetalBuffer,
        map_bl: &MetalBuffer,
        q_out: &MetalBuffer,
        sx: &MetalBuffer,
        t_b: usize,
        seq_l: usize,
        h_q: usize,
    ) {
        let up = UnpackRotParams {
            t_b: t_b as u32,
            seq_l: seq_l as u32,
            h_q: h_q as u32,
            head_dim: 128,
            out_tok_offset: 0,
        };
        let pipe = match h_q {
            8 => &self.ctx.core.sdpa_unpack_rot_q8_8,
            16 => &self.ctx.core.sdpa_unpack_rot_q8_16,
            32 => &self.ctx.core.sdpa_unpack_rot_q8_32,
            other => panic!("unexpected H_Q={other} for sdpa_unpack_rot_q8"),
        };
        pass.dispatch_tg(
            pipe,
            &[ob, map_bl, q_out, sx],
            Some(&up),
            (t_b, 1, 1),
            (256, 1, 1),
        );
    }

    fn encode_rot_bf16_pow2(
        &self,
        pass: &ComputePass,
        x: &MetalBuffer,
        r_out: &MetalBuffer,
        n_rows: usize,
        d_dim: usize,
    ) {
        let gp = GatherParams {
            n_rows: n_rows as u32,
            cols: d_dim as u32,
        };
        let pipe = match d_dim {
            1024 => &self.ctx.core.rot_bf16_pow2_1024,
            2048 => &self.ctx.core.rot_bf16_pow2_2048,
            4096 => &self.ctx.core.rot_bf16_pow2_4096,
            other => panic!("unexpected D_DIM={other} for rot_bf16_pow2"),
        };
        pass.dispatch_tg(pipe, &[x, r_out], Some(&gp), (n_rows, 1, 1), (256, 1, 1));
    }

    fn encode_swiglu_rot_q8(
        &self,
        pass: &ComputePass,
        gu: &MetalBuffer,
        q_out: &MetalBuffer,
        sx: &MetalBuffer,
        t_len: usize,
    ) {
        let sp = SwiGluParams {
            t_len: t_len as u32,
            inter_dim: self.intermediate_size as u32,
        };
        let pipe = match self.intermediate_size {
            3072 => &self.ctx.core.swiglu_3072_q8,
            6144 => &self.ctx.core.swiglu_6144_q8,
            9728 => &self.ctx.core.swiglu_9728_q8,
            12288 => &self.ctx.core.swiglu_12288_q8,
            other => panic!("unexpected inter_dim={other} for swiglu_rot_q8"),
        };
        pass.dispatch_tg(
            pipe,
            &[gu, q_out, sx],
            Some(&sp),
            (t_len, 1, 1),
            (256, 1, 1),
        );
    }

    fn encode_swiglu_bf16(
        &self,
        pass: &ComputePass,
        gu: &MetalBuffer,
        out: &MetalBuffer,
        t_len: usize,
    ) {
        let sp = SwiGluParams {
            t_len: t_len as u32,
            inter_dim: self.intermediate_size as u32,
        };
        if self.can_rotate {
            let pipe = match self.intermediate_size {
                3072 => &self.ctx.core.swiglu_3072_bf16,
                6144 => &self.ctx.core.swiglu_6144_bf16,
                9728 => &self.ctx.core.swiglu_9728_bf16,
                12288 => &self.ctx.core.swiglu_12288_bf16,
                _ => {
                    pass.dispatch_threads(
                        &self.ctx.core.swiglu_generic_bf16,
                        &[gu, out],
                        Some(&sp),
                        (self.intermediate_size, t_len, 1),
                        (256.min(self.intermediate_size), 1, 1),
                    );
                    return;
                }
            };
            pass.dispatch_tg(pipe, &[gu, out], Some(&sp), (t_len, 1, 1), (256, 1, 1));
        } else {
            pass.dispatch_threads(
                &self.ctx.core.swiglu_generic_bf16,
                &[gu, out],
                Some(&sp),
                (self.intermediate_size, t_len, 1),
                (256.min(self.intermediate_size), 1, 1),
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_bucket_qkv_and_attn(
        &self,
        pass: &ComputePass,
        pl: &LayerPlan,
        qkv_out: &MetalBuffer,
        k_st: &MetalBuffer,
        v_st: &MetalBuffer,
        k_qt: &MetalBuffer,
        v_qt: &MetalBuffer,
        p_static: usize,
        p_qtail: usize,
        bm: &BucketGpuMeta,
        pos: &MetalBuffer,
        rope: &RopeLut,
        q_pack: &MetalBuffer,
        k_pack: &MetalBuffer,
        v_pack: &MetalBuffer,
        sdpa_out: &MetalBuffer,
    ) {
        let q_sg = pl.n_heads.min(8);
        let qp = QPackParams {
            bsz: bm.bsz as u32,
            seq_l: bm.max_len as u32,
            h_q: pl.n_heads as u32,
            head_dim: pl.head_dim as u32,
            in_stride: pl.qkv_out as u32,
            has_norm: u32::from(pl.has_qn),
            sg_per_tg: q_sg as u32,
            eps: self.eps,
        };
        pass.dispatch_tg(
            &self.ctx.core.q_norm_rope_pack,
            &[
                qkv_out,
                &pl.q_norm_w,
                &bm.g_idx,
                pos,
                &rope.cos_tab,
                &rope.sin_tab,
                q_pack,
            ],
            Some(&qp),
            (pl.n_heads.div_ceil(q_sg), bm.max_len, bm.bsz),
            (q_sg * 32, 1, 1),
        );

        let prefix_len = p_static + p_qtail;
        let total_pl = prefix_len + bm.max_len;
        let kv_sg = pl.n_kv.min(4);
        let kvp = KvPack2Params {
            bsz: bm.bsz as u32,
            seq_l: bm.max_len as u32,
            p_static: p_static as u32,
            p_qtail: p_qtail as u32,
            h_kv: pl.n_kv as u32,
            head_dim: pl.head_dim as u32,
            in_stride: pl.qkv_out as u32,
            k_off: pl.k_off as u32,
            v_off: pl.v_off as u32,
            has_norm: u32::from(pl.has_kn),
            sg_per_tg: kv_sg as u32,
            write_delta: 0,
            eps: self.eps,
        };
        pass.dispatch_tg(
            &self.ctx.core.kv_norm_rope_pack_2level,
            &[
                qkv_out,
                &pl.k_norm_w,
                k_st,
                v_st,
                k_qt,
                v_qt,
                &bm.g_idx,
                pos,
                &rope.cos_tab,
                &rope.sin_tab,
                k_pack,
                v_pack,
                &self.ctx.dummy_buf,
                &self.ctx.dummy_buf,
            ],
            Some(&kvp),
            (pl.n_kv.div_ceil(kv_sg), total_pl, bm.bsz),
            (kv_sg * 32, 1, 1),
        );

        self.encode_flash_attn_causal(
            pass,
            q_pack,
            k_pack,
            v_pack,
            sdpa_out,
            bm.has_empty_tile.then_some(&bm.max_k_per_b),
            bm.bsz,
            pl.n_heads,
            pl.n_kv,
            bm.max_len,
            total_pl,
            prefix_len,
            pl.head_dim,
            pl.scale,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_varlen_doc_qkv_and_attn(
        &self,
        pass: &ComputePass,
        pl: &LayerPlan,
        qkv_out: &MetalBuffer,
        k_st: &MetalBuffer,
        v_st: &MetalBuffer,
        doc_k_q: &MetalBuffer,
        doc_k_s: &MetalBuffer,
        doc_v_q: &MetalBuffer,
        doc_v_s: &MetalBuffer,
        layer_q_byte_off: usize,
        layer_s_byte_off: usize,
        doc_lens_buf: &MetalBuffer,
        doc_q_offs_buf: &MetalBuffer,
        doc_s_offs_buf: &MetalBuffer,
        prefix_lens_buf: &MetalBuffer,
        g_idx_buf: &MetalBuffer,
        pos: &MetalBuffer,
        rope: &RopeLut,
        bsz: usize,
        l_q: usize,
        p_static: usize,
        max_l_k: usize,
        group_size: usize,
        q_pack: &MetalBuffer,
        k_pack: &MetalBuffer,
        v_pack: &MetalBuffer,
        sdpa_out: &MetalBuffer,
    ) {
        let q_sg = pl.n_heads.min(8);
        let qp = QPackParams {
            bsz: bsz as u32,
            seq_l: l_q as u32,
            h_q: pl.n_heads as u32,
            head_dim: pl.head_dim as u32,
            in_stride: pl.qkv_out as u32,
            has_norm: u32::from(pl.has_qn),
            sg_per_tg: q_sg as u32,
            eps: self.eps,
        };
        pass.dispatch_tg(
            &self.ctx.core.q_norm_rope_pack,
            &[
                qkv_out,
                &pl.q_norm_w,
                g_idx_buf,
                pos,
                &rope.cos_tab,
                &rope.sin_tab,
                q_pack,
            ],
            Some(&qp),
            (pl.n_heads.div_ceil(q_sg), l_q, bsz),
            (q_sg * 32, 1, 1),
        );

        let kv_sg = pl.n_kv.min(4);
        let kvp = KvDequantVarlenDocParams {
            bsz: bsz as u32,
            seq_l: l_q as u32,
            p_static: p_static as u32,
            max_l_k: max_l_k as u32,
            h_kv: pl.n_kv as u32,
            head_dim: pl.head_dim as u32,
            group_size: group_size as u32,
            in_stride: pl.qkv_out as u32,
            k_off: pl.k_off as u32,
            v_off: pl.v_off as u32,
            has_norm: u32::from(pl.has_kn),
            sg_per_tg: kv_sg as u32,
            eps: self.eps,
        };
        pass.dispatch_tg_with_offsets(
            &self.ctx.core.kv_dequant_i8_pack_varlen_doc,
            &[
                (qkv_out, 0),
                (&pl.k_norm_w, 0),
                (k_st, 0),
                (v_st, 0),
                (doc_k_q, layer_q_byte_off),
                (doc_k_s, layer_s_byte_off),
                (doc_v_q, layer_q_byte_off),
                (doc_v_s, layer_s_byte_off),
                (doc_lens_buf, 0),
                (doc_q_offs_buf, 0),
                (doc_s_offs_buf, 0),
                (pos, 0),
                (&rope.cos_tab, 0),
                (&rope.sin_tab, 0),
                (k_pack, 0),
                (v_pack, 0),
            ],
            Some(&kvp),
            (pl.n_kv.div_ceil(kv_sg), max_l_k, bsz),
            (kv_sg * 32, 1, 1),
        );

        let fp = FlashAttnParams {
            bsz: bsz as u32,
            h_q: pl.n_heads as u32,
            h_kv: pl.n_kv as u32,
            l_q: l_q as u32,
            l_k: max_l_k as u32,
            prefix_len: 0,
            head_dim: pl.head_dim as u32,
            scale: pl.scale,
        };
        let pipe = if pl.head_dim == 128 {
            &self.ctx.core.flash_attn_causal_varlen_d128
        } else {
            &self.ctx.core.flash_attn_causal_varlen_generic
        };
        pass.dispatch_tg(
            pipe,
            &[q_pack, k_pack, v_pack, sdpa_out, prefix_lens_buf],
            Some(&fp),
            (l_q.div_ceil(8), pl.n_heads, bsz),
            (256, 1, 1),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_flash_attn_causal(
        &self,
        pass: &ComputePass,
        q: &MetalBuffer,
        k: &MetalBuffer,
        v: &MetalBuffer,
        o: &MetalBuffer,
        last_k: Option<&MetalBuffer>,
        bsz: usize,
        h_q: usize,
        h_kv: usize,
        l_q: usize,
        l_k: usize,
        prefix_len: usize,
        head_dim: usize,
        scale: f32,
    ) {
        let fp = FlashAttnParams {
            bsz: bsz as u32,
            h_q: h_q as u32,
            h_kv: h_kv as u32,
            l_q: l_q as u32,
            l_k: l_k as u32,
            prefix_len: prefix_len as u32,
            head_dim: head_dim as u32,
            scale,
        };
        let buffers = [q, k, v, o, last_k.unwrap_or(&self.ctx.dummy_buf)];
        let (pipe, n) = if head_dim == 128 {
            (
                self.ctx
                    .core
                    .flash_attn_causal_d128
                    .for_batch(last_k.is_some()),
                5,
            )
        } else {
            (&self.ctx.core.flash_attn_causal_generic, 4)
        };
        pass.dispatch_tg(
            pipe,
            &buffers[..n],
            Some(&fp),
            (l_q.div_ceil(8), h_q, bsz),
            (256, 1, 1),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_linear_w8a8(
        &self,
        pass: &ComputePass,
        a: &MetalBuffer,
        sx: &MetalBuffer,
        b: &MetalBuffer,
        b_off: usize,
        sw: &MetalBuffer,
        sw_off: usize,
        c: &MetalBuffer,
        m: usize,
        k: usize,
        n: usize,
    ) {
        let gp = GemmParams {
            m: m as i32,
            k: k as i32,
            n: n as i32,
        };
        if let Some(nax) = &self.ctx.nax {
            let (bm, bn, nsg, pipe) = if m >= 64 && n >= 128 {
                (64usize, 128usize, 4usize, &nax.w8a8_sw8_64x128_4)
            } else if m >= 32 && n >= 128 {
                (32usize, 128usize, 4usize, &nax.w8a8_32x128_4)
            } else {
                (32usize, 32usize, 1usize, &nax.w8a8_32x32_1)
            };
            pass.dispatch_tg_with_offsets(
                pipe,
                &[(a, 0), (b, b_off), (sx, 0), (sw, sw_off), (c, 0)],
                Some(&gp),
                (n.div_ceil(bn), m.div_ceil(bm), 1),
                (nsg * 32, 1, 1),
            );
        } else {
            pass.dispatch_tg_with_offsets(
                &self.ctx.core.gemm_w8a8_fallback,
                &[(a, 0), (b, b_off), (sx, 0), (sw, sw_off), (c, 0)],
                Some(&gp),
                (n.div_ceil(32), m.div_ceil(32), 1),
                (128, 1, 1),
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_linear_w8a16(
        &self,
        pass: &ComputePass,
        a: &MetalBuffer,
        b: &MetalBuffer,
        b_off: usize,
        sw: &MetalBuffer,
        sw_off: usize,
        c: &MetalBuffer,
        m: usize,
        k: usize,
        n: usize,
    ) {
        let gp = GemmParams {
            m: m as i32,
            k: k as i32,
            n: n as i32,
        };
        if let Some(nax) = &self.ctx.nax
            && n >= 128
        {
            let (bm, bn, nsg, pipe) = if m >= 48 {
                (64usize, 128usize, 4usize, &nax.w8a16_64x128_4)
            } else {
                (32usize, 128usize, 4usize, &nax.w8a16_32x128_4)
            };
            pass.dispatch_tg_with_offsets(
                pipe,
                &[(a, 0), (b, b_off), (sw, sw_off), (c, 0)],
                Some(&gp),
                (n.div_ceil(bn), m.div_ceil(bm), 1),
                (nsg * 32, 1, 1),
            );
        } else {
            pass.dispatch_tg_with_offsets(
                &self.ctx.core.gemm_w8a16_fallback,
                &[(a, 0), (b, b_off), (sw, sw_off), (c, 0)],
                Some(&gp),
                (n.div_ceil(32), m.div_ceil(32), 1),
                (128, 1, 1),
            );
        }
    }
}

enum TailOp<'a> {
    BinaryHead(&'a MetalBuffer),
    L2Normalize(usize),
}

enum TailResult {
    Probs(Vec<f64>),
    Embeddings(Vec<Vec<f32>>),
}

#[inline]
fn layer_kv_or_dummy<'a>(
    prefix: Option<&'a KvCachePrefix>,
    idx: usize,
    dummy: &'a MetalBuffer,
) -> (&'a MetalBuffer, &'a MetalBuffer) {
    match prefix {
        Some(p) if idx < p.layers.len() => (&p.layers[idx].k, &p.layers[idx].v),
        _ => (dummy, dummy),
    }
}
