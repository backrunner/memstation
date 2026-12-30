//! Pure-Rust `objc2-metal` GPU device, shared unified-memory buffers, runtime MSL
//! compilation, Metal 4 NAX probing, and single-command-buffer compute dispatch.

use crate::error::{MetalError, Result};
use crate::metal::shaders::{CORE_MSL_SOURCE, NAX_MSL_SOURCE};
use half::bf16;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBuffer, MTLCommandBuffer, MTLCommandBufferStatus, MTLCommandEncoder, MTLCommandQueue,
    MTLCompileOptions, MTLComputeCommandEncoder, MTLComputePipelineState,
    MTLCreateSystemDefaultDevice, MTLDevice, MTLLanguageVersion, MTLLibrary, MTLResourceOptions,
    MTLSize,
};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::time::Instant;

// ---------------------------------------------------------------------------
// #[repr(C)] parameter structs matching metal/shaders.rs byte-for-byte
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct EmbedParams {
    pub t_len: u32,
    pub hidden_size: u32,
    pub group_size: u32,
    pub bits: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NormParams {
    pub t_len: u32,
    pub d_model: u32,
    pub eps: f32,
    pub has_res: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SwiGluParams {
    pub t_len: u32,
    pub inter_dim: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct UnpackRotParams {
    pub t_b: u32,
    pub seq_l: u32,
    pub h_q: u32,
    pub head_dim: u32,
    pub out_tok_offset: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct QPackParams {
    pub bsz: u32,
    pub seq_l: u32,
    pub h_q: u32,
    pub head_dim: u32,
    pub in_stride: u32,
    pub has_norm: u32,
    pub sg_per_tg: u32,
    pub eps: f32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct KvPack2Params {
    pub bsz: u32,
    pub seq_l: u32,
    pub p_static: u32,
    pub p_qtail: u32,
    pub h_kv: u32,
    pub head_dim: u32,
    pub in_stride: u32,
    pub k_off: u32,
    pub v_off: u32,
    pub has_norm: u32,
    pub sg_per_tg: u32,
    pub write_delta: u32,
    pub eps: f32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct KvDequantVarlenDocParams {
    pub bsz: u32,
    pub seq_l: u32,
    pub p_static: u32,
    pub max_l_k: u32,
    pub h_kv: u32,
    pub head_dim: u32,
    pub group_size: u32,
    pub in_stride: u32,
    pub k_off: u32,
    pub v_off: u32,
    pub has_norm: u32,
    pub sg_per_tg: u32,
    pub eps: f32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FlashAttnParams {
    pub bsz: u32,
    pub h_q: u32,
    pub h_kv: u32,
    pub l_q: u32,
    pub l_k: u32,
    pub prefix_len: u32,
    pub head_dim: u32,
    pub scale: f32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct LastTokAttnParams {
    pub bsz: u32,
    pub h_q: u32,
    pub h_kv: u32,
    pub l_k: u32,
    pub head_dim: u32,
    pub out_row_offset: u32,
    pub scale: f32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct GemmParams {
    pub m: i32,
    pub k: i32,
    pub n: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct GatherParams {
    pub n_rows: u32,
    pub cols: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct BinaryHeadParams {
    pub n_rows: u32,
    pub hidden_size: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct L2NormParams {
    pub n_rows: u32,
    pub hidden_size: u32,
    pub target_dims: u32,
}

// ---------------------------------------------------------------------------
// Send + Sync RAII wrappers around Metal ObjC objects
// ---------------------------------------------------------------------------

/// Apple Silicon unified-memory (`StorageModeShared`) Metal GPU buffer.
///
/// Metal `MTLBuffer` objects are thread-safe by specification; GPU access is
/// serialized through the dedicated `PriorityGPUScheduler` command queue.
pub struct MetalBuffer {
    inner: Retained<ProtocolObject<dyn MTLBuffer>>,
    byte_len: usize,
}

// SAFETY: Metal MTLBuffer is an immutable reference-counted ObjC object whose
// GPU reads/writes are synchronized via MTLCommandBuffer completion.
unsafe impl Send for MetalBuffer {}
unsafe impl Sync for MetalBuffer {}

impl MetalBuffer {
    pub fn byte_len(&self) -> usize {
        self.byte_len
    }

    pub fn raw(&self) -> &ProtocolObject<dyn MTLBuffer> {
        &self.inner
    }

    /// Zero-copy read slice over unified memory (valid after command buffer completion).
    pub fn as_slice<T: Copy>(&self, count: usize) -> &[T] {
        let needed = count * std::mem::size_of::<T>();
        assert!(
            needed <= self.byte_len,
            "MetalBuffer::as_slice out of bounds: need {needed}, len {}",
            self.byte_len
        );
        let ptr = self.inner.contents().as_ptr() as *const T;
        unsafe { std::slice::from_raw_parts(ptr, count) }
    }

    /// Zero-copy mutable slice over unified memory (must only be mutated when GPU is idle on this buffer).
    pub fn as_mut_slice<T: Copy>(&mut self, count: usize) -> &mut [T] {
        let needed = count * std::mem::size_of::<T>();
        assert!(
            needed <= self.byte_len,
            "MetalBuffer::as_mut_slice out of bounds: need {needed}, len {}",
            self.byte_len
        );
        let ptr = self.inner.contents().as_ptr() as *mut T;
        unsafe { std::slice::from_raw_parts_mut(ptr, count) }
    }

    /// Copy host slice into unified-memory buffer starting at byte offset 0.
    pub fn write_slice<T: Copy>(&mut self, data: &[T]) {
        if data.is_empty() {
            return;
        }
        let dst = self.as_mut_slice::<T>(data.len());
        dst.copy_from_slice(data);
    }
}

/// Wrapper around `MTLComputePipelineState` implementing `Send + Sync`.
pub struct Pipeline {
    inner: Retained<ProtocolObject<dyn MTLComputePipelineState>>,
}

// SAFETY: MTLComputePipelineState is immutable and thread-safe per Apple Metal spec.
unsafe impl Send for Pipeline {}
unsafe impl Sync for Pipeline {}

impl Pipeline {
    pub fn raw(&self) -> &ProtocolObject<dyn MTLComputePipelineState> {
        &self.inner
    }
}

/// All universal Metal 3.1+ compute pipelines.
pub struct CorePipelines {
    pub embed_mxfp8: Pipeline,
    pub embed_affine: Pipeline,
    pub embed_bf16: Pipeline,

    pub add_rmsnorm_rot_q8_1024: Pipeline,
    pub add_rmsnorm_rot_q8_2048: Pipeline,
    pub add_rmsnorm_rot_q8_2560: Pipeline,
    pub add_rmsnorm_rot_q8_4096: Pipeline,

    pub add_rmsnorm_rot_bf16_1024: Pipeline,
    pub add_rmsnorm_rot_bf16_2048: Pipeline,
    pub add_rmsnorm_rot_bf16_2560: Pipeline,
    pub add_rmsnorm_rot_bf16_4096: Pipeline,

    pub sdpa_unpack_rot_q8_8: Pipeline,
    pub sdpa_unpack_rot_q8_16: Pipeline,
    pub sdpa_unpack_rot_q8_32: Pipeline,

    pub rot_bf16_pow2_1024: Pipeline,
    pub rot_bf16_pow2_2048: Pipeline,
    pub rot_bf16_pow2_4096: Pipeline,

    pub swiglu_3072_q8: Pipeline,
    pub swiglu_3072_bf16: Pipeline,
    pub swiglu_6144_q8: Pipeline,
    pub swiglu_6144_bf16: Pipeline,
    pub swiglu_9728_q8: Pipeline,
    pub swiglu_9728_bf16: Pipeline,
    pub swiglu_12288_q8: Pipeline,
    pub swiglu_12288_bf16: Pipeline,

    pub add_rmsnorm_generic_bf16: Pipeline,
    pub add_rmsnorm_final_bf16: Pipeline,
    pub swiglu_generic_bf16: Pipeline,
    pub unpack_sdpa_vec4: Pipeline,
    pub gather_rows_bf16: Pipeline,
    pub gather_rows_i8_sx: Pipeline,

    pub q_norm_rope_pack: Pipeline,
    pub kv_norm_rope_pack_2level: Pipeline,
    pub kv_dequant_i8_pack_varlen_doc: Pipeline,

    pub(super) flash_attn_causal_d128: AttentionPipelines,
    pub flash_attn_causal_generic: Pipeline,
    pub flash_attn_causal_varlen_d128: Pipeline,
    pub flash_attn_causal_varlen_generic: Pipeline,
    pub flash_attn_last_tok_bf16: Pipeline,

    pub gemm_w8a16_fallback: Pipeline,
    pub gemm_w8a8_fallback: Pipeline,

    pub binary_head_sigmoid_f32: Pipeline,
    pub l2_normalize_f32: Pipeline,
}

/// Optional Metal 4.0 NAX MPP `matmul2d` compute pipelines (enabled on M5+ NAX GPUs).
pub struct NaxPipelines {
    pub w8a8_sw8_64x128_4: Pipeline,
    pub w8a8_32x128_4: Pipeline,
    pub w8a8_32x32_1: Pipeline,
    pub w8a16_64x128_4: Pipeline,
    pub w8a16_32x128_4: Pipeline,
}

/// Shared Apple Silicon Metal device, command queue, compiled shader pipelines,
/// and NAX hardware capability state.
pub struct MetalContext {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    device_name: String,
    nax_probe_info: String,
    pub core: CorePipelines,
    pub nax: Option<NaxPipelines>,
    pub dummy_buf: MetalBuffer,
}

// SAFETY: MTLDevice and MTLCommandQueue are thread-safe per Apple Metal specification.
unsafe impl Send for MetalContext {}
unsafe impl Sync for MetalContext {}

impl MetalContext {
    /// Initialize the default Apple Silicon Metal GPU, compile universal MSL 3.1+
    /// shaders, and probe Metal 4.0 NAX W8A8/W8A16 hardware acceleration.
    pub fn new() -> Result<Self> {
        autoreleasepool(|_| {
            let device = MTLCreateSystemDefaultDevice().ok_or_else(|| {
                MetalError::MetalInit("MTLCreateSystemDefaultDevice returned nil".to_string())
            })?;
            let device_name = device.name().to_string();
            let queue = device.newCommandQueue().ok_or_else(|| {
                MetalError::MetalInit("failed to create MTLCommandQueue".to_string())
            })?;

            let core_lib = compile_library(
                &device,
                CORE_MSL_SOURCE,
                &[
                    MTLLanguageVersion::Version3_2,
                    MTLLanguageVersion::Version3_1,
                ],
            )?;

            let mk = |name: &str| make_pipeline(&device, &core_lib, name);
            let core = CorePipelines {
                embed_mxfp8: mk("embed_lookup_mxfp8")?,
                embed_affine: mk("embed_lookup_affine")?,
                embed_bf16: mk("embed_lookup_bf16")?,

                add_rmsnorm_rot_q8_1024: mk("add_rmsnorm_rot_q8_1024")?,
                add_rmsnorm_rot_q8_2048: mk("add_rmsnorm_rot_q8_2048")?,
                add_rmsnorm_rot_q8_2560: mk("add_rmsnorm_rot_q8_2560")?,
                add_rmsnorm_rot_q8_4096: mk("add_rmsnorm_rot_q8_4096")?,

                add_rmsnorm_rot_bf16_1024: mk("add_rmsnorm_rot_bf16_1024")?,
                add_rmsnorm_rot_bf16_2048: mk("add_rmsnorm_rot_bf16_2048")?,
                add_rmsnorm_rot_bf16_2560: mk("add_rmsnorm_rot_bf16_2560")?,
                add_rmsnorm_rot_bf16_4096: mk("add_rmsnorm_rot_bf16_4096")?,

                sdpa_unpack_rot_q8_8: mk("sdpa_unpack_rot_q8_8")?,
                sdpa_unpack_rot_q8_16: mk("sdpa_unpack_rot_q8_16")?,
                sdpa_unpack_rot_q8_32: mk("sdpa_unpack_rot_q8_32")?,

                rot_bf16_pow2_1024: mk("rot_bf16_pow2_1024")?,
                rot_bf16_pow2_2048: mk("rot_bf16_pow2_2048")?,
                rot_bf16_pow2_4096: mk("rot_bf16_pow2_4096")?,

                swiglu_3072_q8: mk("swiglu_3072_q8")?,
                swiglu_3072_bf16: mk("swiglu_3072_bf16")?,
                swiglu_6144_q8: mk("swiglu_6144_q8")?,
                swiglu_6144_bf16: mk("swiglu_6144_bf16")?,
                swiglu_9728_q8: mk("swiglu_9728_q8")?,
                swiglu_9728_bf16: mk("swiglu_9728_bf16")?,
                swiglu_12288_q8: mk("swiglu_12288_q8")?,
                swiglu_12288_bf16: mk("swiglu_12288_bf16")?,

                add_rmsnorm_generic_bf16: mk("add_rmsnorm_generic_bf16")?,
                add_rmsnorm_final_bf16: mk("add_rmsnorm_final_bf16")?,
                swiglu_generic_bf16: mk("swiglu_generic_bf16")?,
                unpack_sdpa_vec4: mk("unpack_sdpa_vec4")?,
                gather_rows_bf16: mk("gather_rows_bf16")?,
                gather_rows_i8_sx: mk("gather_rows_i8_sx")?,

                q_norm_rope_pack: mk("q_norm_rope_pack")?,
                kv_norm_rope_pack_2level: mk("kv_norm_rope_pack_2level")?,
                kv_dequant_i8_pack_varlen_doc: mk("kv_dequant_i8_pack_varlen_doc")?,

                flash_attn_causal_d128: AttentionPipelines::new(
                    &device,
                    &core_lib,
                    "flash_attn_causal_d128",
                )?,
                flash_attn_causal_generic: mk("flash_attn_causal_generic")?,
                flash_attn_causal_varlen_d128: mk("flash_attn_causal_varlen_d128")?,
                flash_attn_causal_varlen_generic: mk("flash_attn_causal_varlen_generic")?,
                flash_attn_last_tok_bf16: mk("flash_attn_last_tok_bf16")?,

                gemm_w8a16_fallback: mk("gemm_w8a16_fallback")?,
                gemm_w8a8_fallback: mk("gemm_w8a8_fallback")?,

                binary_head_sigmoid_f32: mk("binary_head_sigmoid_f32")?,
                l2_normalize_f32: mk("l2_normalize_f32")?,
            };

            let dummy_buf = alloc_buffer(&device, 64)?;
            let mut ctx = Self {
                device,
                queue,
                device_name,
                nax_probe_info: String::new(),
                core,
                nax: None,
                dummy_buf,
            };

            // Probe Metal 4.0 NAX MPP matmul2d (cleanly falls back to Metal 3 on M1–M4).
            match ctx.try_init_nax() {
                Ok((Some(nax), info)) => {
                    tracing::info!(
                        device = %ctx.device_name,
                        info = %info,
                        "Metal 4.0 NAX W8A8/W8A16 tensor ops verified and enabled"
                    );
                    ctx.nax_probe_info = info;
                    ctx.nax = Some(nax);
                }
                Ok((None, info)) => {
                    tracing::info!(
                        device = %ctx.device_name,
                        info = %info,
                        "Metal 4.0 NAX probe not faster or unavailable; using Metal 3 simdgroup_matrix fallback"
                    );
                    ctx.nax_probe_info = info;
                }
                Err(err) => {
                    tracing::info!(
                        device = %ctx.device_name,
                        reason = %err,
                        "Metal 4.0 NAX unavailable on this GPU/OS; using Metal 3 simdgroup_matrix fallback"
                    );
                    ctx.nax_probe_info = err.to_string();
                }
            }

            Ok(ctx)
        })
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn supports_nax(&self) -> bool {
        self.nax.is_some()
    }

    pub fn nax_probe_info(&self) -> &str {
        &self.nax_probe_info
    }

    pub fn alloc_buffer(&self, byte_len: usize) -> Result<MetalBuffer> {
        alloc_buffer(&self.device, byte_len)
    }

    pub fn buffer_from_slice<T: Copy>(&self, data: &[T]) -> Result<MetalBuffer> {
        let actual_bytes = std::mem::size_of_val(data);
        let byte_len = actual_bytes.max(16);
        if actual_bytes < byte_len {
            let mut buf = self.alloc_buffer(byte_len)?;
            // Zero the entire 16-byte buffer, then copy only `actual_bytes` so Metal
            // never reads past the caller's smaller heap allocation.
            buf.as_mut_slice::<u8>(byte_len).fill(0);
            if !data.is_empty() {
                buf.write_slice(data);
            }
            return Ok(buf);
        }
        let ptr = NonNull::new(data.as_ptr() as *mut c_void).ok_or_else(|| {
            MetalError::MetalInit("null slice pointer for MetalBuffer".to_string())
        })?;
        let raw = unsafe {
            self.device.newBufferWithBytes_length_options(
                ptr,
                byte_len,
                MTLResourceOptions::StorageModeShared,
            )
        }
        .ok_or_else(|| {
            MetalError::MetalInit(format!(
                "failed to allocate Metal buffer of {byte_len} bytes"
            ))
        })?;
        Ok(MetalBuffer {
            inner: raw,
            byte_len,
        })
    }

    /// Begin a single Metal command buffer + serial compute encoder pass.
    pub fn begin_pass(&self) -> Result<ComputePass> {
        let cmd = self.queue.commandBuffer().ok_or_else(|| {
            MetalError::GpuExecution("failed to create MTLCommandBuffer".to_string())
        })?;
        let enc = cmd.computeCommandEncoder().ok_or_else(|| {
            MetalError::GpuExecution("failed to create MTLComputeCommandEncoder".to_string())
        })?;
        Ok(ComputePass { cmd, enc })
    }

    /// Attempt to compile Metal 4.0 NAX MPP shaders, verify numerical accuracy
    /// against an exact CPU FP32 reference, and benchmark against Metal 3 fallback.
    fn try_init_nax(&self) -> Result<(Option<NaxPipelines>, String)> {
        let nax_lib = compile_library(
            &self.device,
            NAX_MSL_SOURCE,
            &[MTLLanguageVersion::Version4_0],
        )?;
        let mk = |name: &str| make_pipeline(&self.device, &nax_lib, name);
        let nax = NaxPipelines {
            w8a8_sw8_64x128_4: mk("nax_w8a8_sw8_64x128_4")?,
            w8a8_32x128_4: mk("nax_w8a8_32x128_4")?,
            w8a8_32x32_1: mk("nax_w8a8_32x32_1")?,
            w8a16_64x128_4: mk("nax_w8a16_64x128_4")?,
            w8a16_32x128_4: mk("nax_w8a16_32x128_4")?,
        };

        // 1. Deterministic numerical self-check on 64x128 W8A8 & W8A16 vs CPU FP32 reference.
        let (m, k, n) = (64usize, 128usize, 128usize);
        let mut a_i8 = vec![0i8; m * k];
        let mut b_i8 = vec![0i8; n * k];
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next_i8 = || -> i8 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (((seed >> 32) % 129) as i32 - 64) as i8
        };
        for v in &mut a_i8 {
            *v = next_i8();
        }
        for v in &mut b_i8 {
            *v = next_i8();
        }
        let sx = vec![0.01f32; m];
        let sw = vec![0.02f32; n];
        let a_bf: Vec<u16> = a_i8
            .iter()
            .map(|&v| bf16::from_f32((v as f32) * 0.01).to_bits())
            .collect();

        let mut ref_f32 = vec![0.0f32; m * n];
        for r in 0..m {
            for c in 0..n {
                let mut acc = 0i32;
                for kk in 0..k {
                    acc += (a_i8[r * k + kk] as i32) * (b_i8[c * k + kk] as i32);
                }
                ref_f32[r * n + c] = (acc as f32) * 0.01 * 0.02;
            }
        }

        let buf_a8 = self.buffer_from_slice(&a_i8)?;
        let buf_abf = self.buffer_from_slice(&a_bf)?;
        let buf_b8 = self.buffer_from_slice(&b_i8)?;
        let buf_sx = self.buffer_from_slice(&sx)?;
        let buf_sw = self.buffer_from_slice(&sw)?;
        let buf_c8 = self.alloc_buffer(m * n * 2)?;
        let buf_c16 = self.alloc_buffer(m * n * 2)?;

        let gp = GemmParams {
            m: m as i32,
            k: k as i32,
            n: n as i32,
        };
        let pass = self.begin_pass()?;
        pass.dispatch_tg(
            &nax.w8a8_sw8_64x128_4,
            &[&buf_a8, &buf_b8, &buf_sx, &buf_sw, &buf_c8],
            Some(&gp),
            (n.div_ceil(128), m.div_ceil(64), 1),
            (128, 1, 1),
        );
        pass.dispatch_tg(
            &nax.w8a16_64x128_4,
            &[&buf_abf, &buf_b8, &buf_sw, &buf_c16],
            Some(&gp),
            (n.div_ceil(128), m.div_ceil(64), 1),
            (128, 1, 1),
        );
        pass.commit_and_wait()?;

        let out_c8 = buf_c8.as_slice::<u16>(m * n);
        let out_c16 = buf_c16.as_slice::<u16>(m * n);
        let mut ref_sq = 0.0f64;
        let mut err8_sq = 0.0f64;
        let mut err16_sq = 0.0f64;
        for i in 0..m * n {
            let rv = ref_f32[i] as f64;
            let v8 = bf16::from_bits(out_c8[i]).to_f32() as f64;
            let v16 = bf16::from_bits(out_c16[i]).to_f32() as f64;
            if !v8.is_finite() || !v16.is_finite() {
                return Ok((None, "non-finite NAX output".to_string()));
            }
            ref_sq += rv * rv;
            err8_sq += (v8 - rv) * (v8 - rv);
            err16_sq += (v16 - rv) * (v16 - rv);
        }
        let ref_rms = (ref_sq / ((m * n) as f64)).sqrt().max(1e-6);
        let rel8 = (err8_sq / ((m * n) as f64)).sqrt() / ref_rms;
        let rel16 = (err16_sq / ((m * n) as f64)).sqrt() / ref_rms;
        if rel8 > 0.02 || rel16 > 0.02 {
            let msg = format!("numerical self-check failed: rel8={rel8:.5}, rel16={rel16:.5}");
            tracing::warn!("{msg}");
            return Ok((None, msg));
        }

        // 2. Quick pipelined throughput check on (1024, 2560) x (4096, 2560)^T
        //    to avoid software-emulated matmul2d on non-NAX hardware.
        let (bm, bk, bn) = (1024usize, 2560usize, 4096usize);
        let pa = self.alloc_buffer(bm * bk)?;
        let pabf = self.alloc_buffer(bm * bk * 2)?;
        let pb = self.alloc_buffer(bn * bk)?;
        let psx = self.buffer_from_slice(&vec![0.01f32; bm])?;
        let psw = self.buffer_from_slice(&vec![0.01f32; bn])?;
        let pc = self.alloc_buffer(bm * bn * 2)?;
        let bgp = GemmParams {
            m: bm as i32,
            k: bk as i32,
            n: bn as i32,
        };

        // Warmup both paths once.
        let wp = self.begin_pass()?;
        wp.dispatch_tg(
            &nax.w8a8_sw8_64x128_4,
            &[&pa, &pb, &psx, &psw, &pc],
            Some(&bgp),
            (bn.div_ceil(128), bm.div_ceil(64), 1),
            (128, 1, 1),
        );
        wp.dispatch_tg(
            &self.core.gemm_w8a16_fallback,
            &[&pabf, &pb, &psw, &pc],
            Some(&bgp),
            (bn.div_ceil(32), bm.div_ceil(32), 1),
            (128, 1, 1),
        );
        wp.commit_and_wait()?;

        let t0 = Instant::now();
        let p_fb = self.begin_pass()?;
        for _ in 0..4 {
            p_fb.dispatch_tg(
                &self.core.gemm_w8a16_fallback,
                &[&pabf, &pb, &psw, &pc],
                Some(&bgp),
                (bn.div_ceil(32), bm.div_ceil(32), 1),
                (128, 1, 1),
            );
        }
        p_fb.commit_and_wait()?;
        let fb_secs = t0.elapsed().as_secs_f64();

        let t1 = Instant::now();
        let p_nax = self.begin_pass()?;
        for _ in 0..4 {
            p_nax.dispatch_tg(
                &nax.w8a8_sw8_64x128_4,
                &[&pa, &pb, &psx, &psw, &pc],
                Some(&bgp),
                (bn.div_ceil(128), bm.div_ceil(64), 1),
                (128, 1, 1),
            );
        }
        p_nax.commit_and_wait()?;
        let nax_secs = t1.elapsed().as_secs_f64();

        tracing::debug!(
            fb_ms = fb_secs * 1000.0,
            nax_ms = nax_secs * 1000.0,
            speedup = fb_secs / nax_secs.max(1e-9),
            "Metal 4.0 NAX vs Metal 3 fallback micro-benchmark"
        );

        let speedup = fb_secs / nax_secs.max(1e-9);
        let info = format!(
            "rel8={rel8:.5}, rel16={rel16:.5}, fb_ms={:.2}, nax_ms={:.2}, speedup={speedup:.2}x",
            fb_secs * 1000.0,
            nax_secs * 1000.0
        );
        if nax_secs > 0.0 && speedup >= 1.15 {
            Ok((Some(nax), info))
        } else {
            Ok((None, info))
        }
    }
}

/// Active single-command-buffer serial compute pass.
pub struct ComputePass {
    cmd: Retained<ProtocolObject<dyn MTLCommandBuffer>>,
    enc: Retained<ProtocolObject<dyn MTLComputeCommandEncoder>>,
}

impl ComputePass {
    /// Dispatch a compute kernel by explicit threadgroup grid `(tg_x, tg_y, tg_z)`
    /// and threads-per-threadgroup `(th_x, th_y, th_z)`.
    pub fn dispatch_tg<P: Copy>(
        &self,
        pipeline: &Pipeline,
        buffers: &[&MetalBuffer],
        params: Option<&P>,
        threadgroups: (usize, usize, usize),
        threads_per_tg: (usize, usize, usize),
    ) {
        if threadgroups.0 == 0 || threadgroups.1 == 0 || threadgroups.2 == 0 {
            return;
        }
        self.enc.setComputePipelineState(pipeline.raw());
        for (idx, buf) in buffers.iter().enumerate() {
            unsafe {
                self.enc.setBuffer_offset_atIndex(Some(buf.raw()), 0, idx);
            }
        }
        if let Some(p) = params {
            let ptr = NonNull::from(p).cast::<c_void>();
            unsafe {
                self.enc
                    .setBytes_length_atIndex(ptr, std::mem::size_of::<P>(), buffers.len());
            }
        }
        self.enc.dispatchThreadgroups_threadsPerThreadgroup(
            MTLSize {
                width: threadgroups.0,
                height: threadgroups.1,
                depth: threadgroups.2,
            },
            MTLSize {
                width: threads_per_tg.0,
                height: threads_per_tg.1,
                depth: threads_per_tg.2,
            },
        );
    }

    /// Dispatch a compute kernel with exact non-uniform grid size `threads` (Apple Silicon supports non-uniform threadgroups).
    pub fn dispatch_threads<P: Copy>(
        &self,
        pipeline: &Pipeline,
        buffers: &[&MetalBuffer],
        params: Option<&P>,
        threads: (usize, usize, usize),
        threads_per_tg: (usize, usize, usize),
    ) {
        if threads.0 == 0 || threads.1 == 0 || threads.2 == 0 {
            return;
        }
        self.enc.setComputePipelineState(pipeline.raw());
        for (idx, buf) in buffers.iter().enumerate() {
            unsafe {
                self.enc.setBuffer_offset_atIndex(Some(buf.raw()), 0, idx);
            }
        }
        if let Some(p) = params {
            let ptr = NonNull::from(p).cast::<c_void>();
            unsafe {
                self.enc
                    .setBytes_length_atIndex(ptr, std::mem::size_of::<P>(), buffers.len());
            }
        }
        self.enc.dispatchThreads_threadsPerThreadgroup(
            MTLSize {
                width: threads.0,
                height: threads.1,
                depth: threads.2,
            },
            MTLSize {
                width: threads_per_tg.0.min(threads.0),
                height: threads_per_tg.1.min(threads.1),
                depth: threads_per_tg.2.min(threads.2),
            },
        );
    }

    /// Dispatch a kernel binding a buffer with explicit byte offset for one slot (useful for sliced weights like `last_q` / `last_kv`).
    pub fn dispatch_tg_with_offsets<P: Copy>(
        &self,
        pipeline: &Pipeline,
        buffers: &[(&MetalBuffer, usize)],
        params: Option<&P>,
        threadgroups: (usize, usize, usize),
        threads_per_tg: (usize, usize, usize),
    ) {
        if threadgroups.0 == 0 || threadgroups.1 == 0 || threadgroups.2 == 0 {
            return;
        }
        self.enc.setComputePipelineState(pipeline.raw());
        for (idx, (buf, off)) in buffers.iter().enumerate() {
            unsafe {
                self.enc
                    .setBuffer_offset_atIndex(Some(buf.raw()), *off, idx);
            }
        }
        if let Some(p) = params {
            let ptr = NonNull::from(p).cast::<c_void>();
            unsafe {
                self.enc
                    .setBytes_length_atIndex(ptr, std::mem::size_of::<P>(), buffers.len());
            }
        }
        self.enc.dispatchThreadgroups_threadsPerThreadgroup(
            MTLSize {
                width: threadgroups.0,
                height: threadgroups.1,
                depth: threadgroups.2,
            },
            MTLSize {
                width: threads_per_tg.0,
                height: threads_per_tg.1,
                depth: threads_per_tg.2,
            },
        );
    }

    /// End encoding, submit the command buffer to the GPU, and wait synchronously for completion.
    pub fn commit_and_wait(self) -> Result<()> {
        self.enc.endEncoding();
        self.cmd.commit();
        self.cmd.waitUntilCompleted();
        if self.cmd.status() == MTLCommandBufferStatus::Error {
            let msg = self
                .cmd
                .error()
                .map(|e| e.localizedDescription().to_string())
                .unwrap_or_else(|| "unknown MTLCommandBuffer error".to_string());
            return Err(MetalError::GpuExecution(msg));
        }
        Ok(())
    }
}

fn alloc_buffer(device: &ProtocolObject<dyn MTLDevice>, byte_len: usize) -> Result<MetalBuffer> {
    let aligned_len = byte_len.max(16);
    let raw = device
        .newBufferWithLength_options(aligned_len, MTLResourceOptions::StorageModeShared)
        .ok_or_else(|| {
            MetalError::MetalInit(format!(
                "failed to allocate Metal buffer of {aligned_len} bytes"
            ))
        })?;
    Ok(MetalBuffer {
        inner: raw,
        byte_len: aligned_len,
    })
}

fn compile_library(
    device: &ProtocolObject<dyn MTLDevice>,
    source: &str,
    versions: &[MTLLanguageVersion],
) -> Result<Retained<ProtocolObject<dyn MTLLibrary>>> {
    let ns_src = NSString::from_str(source);
    let mut last_err = String::new();
    for &ver in versions {
        let opts = MTLCompileOptions::new();
        opts.setLanguageVersion(ver);
        match device.newLibraryWithSource_options_error(&ns_src, Some(&opts)) {
            Ok(lib) => return Ok(lib),
            Err(err) => {
                last_err = err.localizedDescription().to_string();
            }
        }
    }
    Err(MetalError::ShaderCompile(last_err))
}

/// A single attention algorithm specialized for dense and padded batches.
/// Dense execution needs no per-sequence bound load.
pub(super) struct AttentionPipelines {
    dense: Pipeline,
    bounded: Pipeline,
}

impl AttentionPipelines {
    fn new(
        device: &ProtocolObject<dyn MTLDevice>,
        library: &ProtocolObject<dyn MTLLibrary>,
        name: &str,
    ) -> Result<Self> {
        Ok(Self {
            dense: build_pipeline(device, library, name, Some(false))?,
            bounded: build_pipeline(device, library, name, Some(true))?,
        })
    }

    pub(super) fn for_batch(&self, bounded: bool) -> &Pipeline {
        if bounded { &self.bounded } else { &self.dense }
    }
}

fn make_pipeline(
    device: &ProtocolObject<dyn MTLDevice>,
    library: &ProtocolObject<dyn MTLLibrary>,
    fn_name: &str,
) -> Result<Pipeline> {
    build_pipeline(device, library, fn_name, None)
}

fn build_pipeline(
    device: &ProtocolObject<dyn MTLDevice>,
    library: &ProtocolObject<dyn MTLLibrary>,
    fn_name: &str,
    bounded: Option<bool>,
) -> Result<Pipeline> {
    let ns_name = NSString::from_str(fn_name);
    let func = if let Some(use_bounds) = bounded {
        let values = objc2_metal::MTLFunctionConstantValues::new();
        let mut value = u32::from(use_bounds);
        // SAFETY: constant 0 is an MSL uint. Metal copies the live, aligned
        // u32 while this call is in progress.
        unsafe {
            values.setConstantValue_type_atIndex(
                NonNull::from(&mut value).cast(),
                objc2_metal::MTLDataType::UInt,
                0,
            );
        }
        library
            .newFunctionWithName_constantValues_error(&ns_name, &values)
            .map_err(|e| {
                MetalError::ShaderCompile(format!(
                    "failed to specialize {fn_name:?}: {}",
                    e.localizedDescription()
                ))
            })?
    } else {
        library.newFunctionWithName(&ns_name).ok_or_else(|| {
            MetalError::ShaderCompile(format!("missing Metal function {fn_name:?}"))
        })?
    };
    let pso = device
        .newComputePipelineStateWithFunction_error(&func)
        .map_err(|e| {
            MetalError::ShaderCompile(format!(
                "failed to build pipeline state for {fn_name:?}: {}",
                e.localizedDescription()
            ))
        })?;
    Ok(Pipeline { inner: pso })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_from_slice_handles_small_slices_below_16_bytes_safely() {
        let Ok(ctx) = MetalContext::new() else {
            return;
        };
        let one: [u32; 1] = [0x1234_5678];
        let buf = ctx.buffer_from_slice(&one).unwrap();
        assert!(buf.byte_len() >= 16);
        assert_eq!(buf.as_slice::<u32>(1)[0], 0x1234_5678);
        assert_eq!(buf.as_slice::<u32>(4)[1..], [0, 0, 0]);

        let two: [u32; 2] = [42, 99];
        let buf2 = ctx.buffer_from_slice(&two).unwrap();
        assert_eq!(buf2.as_slice::<u32>(2), &[42, 99]);
        assert_eq!(buf2.as_slice::<u32>(4)[2..], [0, 0]);
    }

    #[test]
    fn causal_attention_keeps_prefix_and_skips_padded_rows() {
        if MTLCreateSystemDefaultDevice().is_none() {
            return;
        }
        let ctx = MetalContext::new().expect("compile attention pipelines");
        autoreleasepool(|_| {
            for dim in [128] {
                for prefix in [0, 43] {
                    check_attention_rows(&ctx, dim, prefix);
                }
            }
        });
    }

    fn check_attention_rows(ctx: &MetalContext, dim: usize, prefix: usize) {
        const HEADS: usize = 4;
        const KV: usize = 2;
        const ROWS: usize = 35;
        const VALID: [usize; 6] = [0, 1, 8, 17, 32, ROWS];
        const GUARD: u16 = 0x7fc1;
        let batch = VALID.len();
        let keys = prefix + ROWS;
        let last: Vec<_> = VALID.iter().map(|&n| (prefix + n) as i32 - 1).collect();
        let ends = ctx.buffer_from_slice(&last).unwrap();
        let count = batch * HEADS * ROWS * dim;
        let data = |n: usize, step: usize| -> Vec<bf16> {
            (0..n)
                .map(|i| bf16::from_f32(((i * step + i / dim) % 31) as f32 / 16.0 - 0.875))
                .collect()
        };
        let q = data(count, 7);
        let k = data(batch * KV * keys * dim, 11);
        let v = data(k.len(), 19);
        let qb = ctx.buffer_from_slice(&q).unwrap();
        let kb = ctx.buffer_from_slice(&k).unwrap();
        let vb = ctx.buffer_from_slice(&v).unwrap();
        let out = ctx.buffer_from_slice(&vec![GUARD; count + 64]).unwrap();
        let params = FlashAttnParams {
            bsz: batch as u32,
            h_q: HEADS as u32,
            h_kv: KV as u32,
            l_q: ROWS as u32,
            l_k: keys as u32,
            prefix_len: prefix as u32,
            head_dim: dim as u32,
            scale: 1.0 / (dim as f32).sqrt(),
        };
        let kernel = &ctx.core.flash_attn_causal_d128;
        let dense = ctx.buffer_from_slice(&vec![GUARD; count + 64]).unwrap();
        let pass = ctx.begin_pass().unwrap();
        for (target, limits, bounded) in [(&out, &ends, true), (&dense, &ctx.dummy_buf, false)] {
            pass.dispatch_tg(
                kernel.for_batch(bounded),
                &[&qb, &kb, &vb, target, limits],
                Some(&params),
                (ROWS.div_ceil(8), HEADS, batch),
                (256, 1, 1),
            );
        }
        pass.commit_and_wait().unwrap();
        let result = out.as_slice::<u16>(count + 64);
        let reference = dense.as_slice::<u16>(count + 64);
        assert!(
            reference[..count]
                .iter()
                .all(|&bits| bf16::from_bits(bits).is_finite())
        );
        assert!(reference[count..].iter().all(|&bits| bits == GUARD));
        for (b, &len) in VALID.iter().enumerate() {
            for h in 0..HEADS {
                let start = (b * HEADS + h) * ROWS * dim;
                let kv = (b * KV + h / (HEADS / KV)) * keys * dim;
                for t in 0..len {
                    let pos = start + t * dim;
                    assert_eq!(result[pos..pos + dim], reference[pos..pos + dim]);
                    let mut weights: Vec<_> = (0..=prefix + t)
                        .map(|j| {
                            let dot: f32 = (0..dim)
                                .map(|d| q[pos + d].to_f32() * k[kv + j * dim + d].to_f32())
                                .sum();
                            dot * params.scale
                        })
                        .collect();
                    let peak = weights.iter().copied().fold(f32::NEG_INFINITY, f32::max);
                    for w in &mut weights {
                        *w = (*w - peak).exp();
                    }
                    let mass: f32 = weights.iter().sum();
                    for (i, &bits) in result[pos..pos + dim].iter().enumerate() {
                        let expected = weights
                            .iter()
                            .enumerate()
                            .map(|(j, x)| x * v[kv + j * dim + i].to_f32())
                            .sum::<f32>()
                            / mass;
                        let value = bf16::from_bits(bits).to_f32();
                        assert!(
                            (expected - value).abs() < 0.005,
                            "d={dim}, prefix={prefix}, b={b}, h={h}, row={t}, column={i}"
                        );
                    }
                }
                assert!(
                    result[start + len * dim..start + ROWS * dim]
                        .iter()
                        .all(|&x| x == GUARD),
                    "padding written at d={dim} b={b}"
                );
            }
        }
        assert!(result[count..].iter().all(|&x| x == GUARD));
    }
}
