//! Pure Metal Shading Language (MSL) compute kernels compiled at runtime via
//! `MTLDevice::newLibraryWithSource_options_error`:
//!
//! - `CORE_MSL_SOURCE`: Universal Metal 3.1+ library (M1–M5+) containing embedding lookups
//!   (MXFP8 E4M3FN+E8M0, MLX affine 2/3/4/6/8-bit, BF16), full-row orthogonal Hadamard/DHT
//!   fused RMSNorm/SwiGLU/SDPA-unpack kernels, RoPE-LUT Q/KV two-level prefix pack kernels,
//!   Causal GQA FlashAttention + Final-Layer Last-Token SDPA, universal `simdgroup_matrix`
//!   W8A16/W8A8 GEMM fallback, 2-row FP32 binary head + sigmoid, and Matryoshka L2 norm.
//! - `NAX_MSL_SOURCE`: Metal 4.0 MPP `matmul2d` NAX W8A8 (`INT8 x INT8 -> INT32 -> BF16`,
//!   L2-swizzled 64x128 tiles) & W8A16 (`BF16 x INT8 -> FP32 -> BF16`) kernels probed
//!   dynamically at startup on Apple Silicon NAX GPUs (M5+).

/// Universal Metal 3.1+ compute shader source (works on all Apple Silicon M1–M5+ GPUs).
pub const CORE_MSL_SOURCE: &str = r#"
#include <metal_stdlib>
#include <metal_simdgroup_matrix>
using namespace metal;

// ---------------------------------------------------------------------------
// Parameter structs (must match #[repr(C)] Rust structs byte-for-byte)
// ---------------------------------------------------------------------------

struct EmbedParams {
    uint t_len;
    uint hidden_size;
    uint group_size;
    uint bits;
};

struct NormParams {
    uint t_len;
    uint d_model;
    float eps;
    uint has_res;
};

struct SwiGluParams {
    uint t_len;
    uint inter_dim;
};

struct UnpackRotParams {
    uint t_b;
    uint seq_l;
    uint h_q;
    uint head_dim;
    uint out_tok_offset;
};

struct QPackParams {
    uint bsz;
    uint seq_l;
    uint h_q;
    uint head_dim;
    uint in_stride;
    uint has_norm;
    uint sg_per_tg;
    float eps;
};

struct KvPack2Params {
    uint bsz;
    uint seq_l;
    uint p_static;
    uint p_qtail;
    uint h_kv;
    uint head_dim;
    uint in_stride;
    uint k_off;
    uint v_off;
    uint has_norm;
    uint sg_per_tg;
    uint write_delta;
    float eps;
};

struct KvDequantVarlenDocParams {
    uint bsz;
    uint seq_l;
    uint p_static;
    uint max_l_k;
    uint h_kv;
    uint head_dim;
    uint group_size;
    uint in_stride;
    uint k_off;
    uint v_off;
    uint has_norm;
    uint sg_per_tg;
    float eps;
};

struct FlashAttnParams {
    uint bsz;
    uint h_q;
    uint h_kv;
    uint l_q;
    uint l_k;
    uint prefix_len;
    uint head_dim;
    float scale;
};

struct LastTokAttnParams {
    uint bsz;
    uint h_q;
    uint h_kv;
    uint l_k;
    uint head_dim;
    uint out_row_offset;
    float scale;
};

struct GemmParams {
    int M;
    int K;
    int N;
};

struct GatherParams {
    uint n_rows;
    uint cols;
};

struct BinaryHeadParams {
    uint n_rows;
    uint hidden_size;
};

struct L2NormParams {
    uint n_rows;
    uint hidden_size;
    uint target_dims;
};

// ---------------------------------------------------------------------------
// OCP MXFP8 (E4M3FN + E8M0) & Affine Embedding Lookup Kernels
// ---------------------------------------------------------------------------

inline float decode_e4m3fn(uint8_t b) {
    float sign = ((b & 0x80u) != 0u) ? -1.0f : 1.0f;
    uint exp = (b >> 3) & 0x0Fu;
    uint mant = b & 0x07u;
    if (exp == 0u) {
        return sign * float(mant) * 0.001953125f;
    }
    if (exp == 15u && mant == 7u) {
        return 0.0f;
    }
    float scale = as_type<float>((exp + 120u) << 23);
    return sign * (1.0f + float(mant) * 0.125f) * scale;
}

inline float decode_e8m0(uint8_t s) {
    if (s == 255u) return 0.0f;
    if (s == 0u) return as_type<float>(0x00400000u);
    return as_type<float>(uint(s) << 23);
}

kernel void embed_lookup_mxfp8(
    device const int32_t* token_ids [[buffer(0)]],
    device const uint8_t* weight_u8 [[buffer(1)]],
    device const uint8_t* scales_u8 [[buffer(2)]],
    device bfloat* out_bf16 [[buffer(3)]],
    constant EmbedParams& p [[buffer(4)]],
    uint2 gid [[thread_position_in_grid]]
) {
    uint col = gid.x;
    uint row = gid.y;
    if (row >= p.t_len || col >= p.hidden_size) return;
    uint tok = uint(token_ids[row]);
    uint groups = p.hidden_size / p.group_size;
    uint g = col / p.group_size;
    uint8_t w = weight_u8[tok * p.hidden_size + col];
    uint8_t s = scales_u8[tok * groups + g];
    out_bf16[row * p.hidden_size + col] = bfloat(decode_e4m3fn(w) * decode_e8m0(s));
}

kernel void embed_lookup_affine(
    device const int32_t* token_ids [[buffer(0)]],
    device const uint8_t* weight_bytes [[buffer(1)]],
    device const bfloat* scales_bf16 [[buffer(2)]],
    device const bfloat* biases_bf16 [[buffer(3)]],
    device bfloat* out_bf16 [[buffer(4)]],
    constant EmbedParams& p [[buffer(5)]],
    uint2 gid [[thread_position_in_grid]]
) {
    uint col = gid.x;
    uint row = gid.y;
    if (row >= p.t_len || col >= p.hidden_size) return;
    uint tok = uint(token_ids[row]);
    uint groups = p.hidden_size / p.group_size;
    uint g = col / p.group_size;
    uint row_bytes = (p.hidden_size * p.bits) / 8u;
    uint bit_pos = col * p.bits;
    uint byte_idx = tok * row_bytes + (bit_pos >> 3);
    uint bit_off = bit_pos & 7u;
    uint32_t acc = uint32_t(weight_bytes[byte_idx]);
    if ((bit_off + p.bits) > 8u) {
        acc |= uint32_t(weight_bytes[byte_idx + 1u]) << 8u;
    }
    if ((bit_off + p.bits) > 16u) {
        acc |= uint32_t(weight_bytes[byte_idx + 2u]) << 16u;
    }
    uint32_t mask = (1u << p.bits) - 1u;
    float q = float((acc >> bit_off) & mask);
    float sc = float(scales_bf16[tok * groups + g]);
    float bi = float(biases_bf16[tok * groups + g]);
    out_bf16[row * p.hidden_size + col] = bfloat(q * sc + bi);
}

kernel void embed_lookup_bf16(
    device const int32_t* token_ids [[buffer(0)]],
    device const bfloat* weight_bf16 [[buffer(1)]],
    device bfloat* out_bf16 [[buffer(2)]],
    constant EmbedParams& p [[buffer(3)]],
    uint2 gid [[thread_position_in_grid]]
) {
    uint col = gid.x;
    uint row = gid.y;
    if (row >= p.t_len || col >= p.hidden_size) return;
    uint tok = uint(token_ids[row]);
    out_bf16[row * p.hidden_size + col] = weight_bf16[tok * p.hidden_size + col];
}

// ---------------------------------------------------------------------------
// Full-Row Symmetric Orthogonal Hadamard (FWHT) & DHT Building Blocks
// ---------------------------------------------------------------------------

inline void fwht128_simdgroup(thread float &v0, thread float &v1, thread float &v2, thread float &v3, uint lane) {
    float a0 = v0 + v1, a1 = v0 - v1;
    float a2 = v2 + v3, a3 = v2 - v3;
    v0 = a0 + a2; v1 = a1 + a3;
    v2 = a0 - a2; v3 = a1 - a3;
    #pragma clang loop unroll(full)
    for (uint mask = 1; mask <= 16; mask <<= 1) {
        float p0 = simd_shuffle_xor(v0, mask);
        float p1 = simd_shuffle_xor(v1, mask);
        float p2 = simd_shuffle_xor(v2, mask);
        float p3 = simd_shuffle_xor(v3, mask);
        bool hi = (lane & mask) != 0;
        v0 = hi ? (p0 - v0) : (v0 + p0);
        v1 = hi ? (p1 - v1) : (v1 + p1);
        v2 = hi ? (p2 - v2) : (v2 + p2);
        v3 = hi ? (p3 - v3) : (v3 + p3);
    }
    constexpr float inv_sqrt128 = 0.08838834764831845f;
    v0 *= inv_sqrt128; v1 *= inv_sqrt128; v2 *= inv_sqrt128; v3 *= inv_sqrt128;
}

inline void fwht32_lanes(thread float &v, uint lane) {
    #pragma clang loop unroll(full)
    for (uint mask = 1; mask <= 16; mask <<= 1) {
        float p = simd_shuffle_xor(v, mask);
        v = ((lane & mask) != 0) ? (p - v) : (v + p);
    }
    v *= 0.1767766952966369f;
}

inline void fwht16_sublanes(thread float &v, uint lane) {
    #pragma clang loop unroll(full)
    for (uint mask = 1; mask <= 8; mask <<= 1) {
        float p = simd_shuffle_xor(v, mask);
        v = ((lane & mask) != 0) ? (p - v) : (v + p);
    }
    v *= 0.25f;
}

inline void fwht8_sublanes(thread float &v, uint lane) {
    #pragma clang loop unroll(full)
    for (uint mask = 1; mask <= 4; mask <<= 1) {
        float p = simd_shuffle_xor(v, mask);
        v = ((lane & mask) != 0) ? (p - v) : (v + p);
    }
    v *= 0.3535533905932738f;
}

inline void fwht4_inplace(thread float &a, thread float &b, thread float &c, thread float &d) {
    float s0 = a + b, d0 = a - b;
    float s1 = c + d, d1 = c - d;
    a = (s0 + s1) * 0.5f;
    b = (d0 + d1) * 0.5f;
    c = (s0 - s1) * 0.5f;
    d = (d0 - d1) * 0.5f;
}

inline void dht5_inplace(thread float &x0, thread float &x1, thread float &x2, thread float &x3, thread float &x4) {
    constexpr float c0 = 0.4472135955f;
    constexpr float c1 = 0.5635220053f;
    constexpr float c2 = -0.0989378428f;
    constexpr float c3 = -0.6246689549f;
    constexpr float c4 = -0.2871288031f;
    float y0 = c0 * (x0 + x1 + x2 + x3 + x4);
    float y1 = c0 * x0 + c1 * x1 + c2 * x2 + c3 * x3 + c4 * x4;
    float y2 = c0 * x0 + c2 * x1 + c4 * x2 + c1 * x3 + c3 * x4;
    float y3 = c0 * x0 + c3 * x1 + c1 * x2 + c4 * x3 + c2 * x4;
    float y4 = c0 * x0 + c4 * x1 + c3 * x2 + c2 * x3 + c1 * x4;
    x0 = y0; x1 = y1; x2 = y2; x3 = y3; x4 = y4;
}

inline void dht3_inplace(thread float &x0, thread float &x1, thread float &x2) {
    constexpr float c0 = 0.5773502692f;
    constexpr float c1 = 0.2113248654f;
    constexpr float c2 = -0.7886751346f;
    float y0 = c0 * (x0 + x1 + x2);
    float y1 = c0 * x0 + c1 * x1 + c2 * x2;
    float y2 = c0 * x0 + c2 * x1 + c1 * x2;
    x0 = y0; x1 = y1; x2 = y2;
}

constant float DHT19_COS[19] = {
    0.229415734f, 0.216941870f, 0.180876437f, 0.125163689f, 0.055829098f,
    -0.019582684f, -0.092865884f, -0.156054348f, -0.202272668f, -0.226282582f,
    -0.226282582f, -0.202272668f, -0.156054348f, -0.092865884f, -0.019582684f,
    0.055829098f, 0.125163689f, 0.180876437f, 0.216941870f
};

constant float DHT19_SIN[19] = {
    0.000000000f, 0.074617751f, 0.141114578f, 0.192264512f, 0.222518995f,
    0.228578404f, 0.209778294f, 0.168162301f, 0.108246148f, 0.037781522f,
    -0.037781522f, -0.108246148f, -0.168162301f, -0.209778294f, -0.228578404f,
    -0.222518995f, -0.192264512f, -0.141114578f, -0.074617751f
};

// ---------------------------------------------------------------------------
// Fused Add + RMSNorm + Full-Row Orthogonal Rotation + Q8 / BF16 (D=1024,2048,2560,4096)
// ---------------------------------------------------------------------------

#define DEFINE_ADD_RMSNORM_ROT_KERNELS(D_MODEL)                                     \
kernel void add_rmsnorm_rot_q8_##D_MODEL(                                           \
    device const bfloat* x [[buffer(0)]],                                           \
    device const bfloat* res [[buffer(1)]],                                         \
    device const bfloat* weight [[buffer(2)]],                                      \
    device bfloat* h_out [[buffer(3)]],                                             \
    device int8_t* q_out [[buffer(4)]],                                             \
    device float* sx [[buffer(5)]],                                                 \
    constant NormParams& p [[buffer(6)]],                                           \
    uint t [[threadgroup_position_in_grid]],                                        \
    uint tid [[thread_index_in_threadgroup]],                                       \
    uint lane [[thread_index_in_simdgroup]],                                        \
    uint sg [[simdgroup_index_in_threadgroup]]                                      \
) {                                                                                 \
    if (t >= p.t_len) return;                                                       \
    constexpr uint N_B128 = D_MODEL / 128;                                          \
    threadgroup float sg_buf[8];                                                    \
    threadgroup float rot_buf[D_MODEL];                                             \
    device bfloat4* h4 = reinterpret_cast<device bfloat4*>(h_out);                  \
    uint row4 = t * (D_MODEL / 4);                                                  \
    uint row_base = t * D_MODEL;                                                    \
    float local_sq = 0.0f;                                                          \
    for (uint i4 = tid; i4 < D_MODEL / 4; i4 += 256) {                              \
        uint i = i4 * 4;                                                            \
        uint idx = row_base + i;                                                    \
        float v0 = float(x[idx + 0]) + (p.has_res ? float(res[idx + 0]) : 0.0f);    \
        float v1 = float(x[idx + 1]) + (p.has_res ? float(res[idx + 1]) : 0.0f);    \
        float v2 = float(x[idx + 2]) + (p.has_res ? float(res[idx + 2]) : 0.0f);    \
        float v3 = float(x[idx + 3]) + (p.has_res ? float(res[idx + 3]) : 0.0f);    \
        if (p.has_res) {                                                            \
            h4[row4 + i4] = bfloat4(bfloat(v0), bfloat(v1), bfloat(v2), bfloat(v3));\
        }                                                                           \
        rot_buf[i + 0] = v0; rot_buf[i + 1] = v1;                                   \
        rot_buf[i + 2] = v2; rot_buf[i + 3] = v3;                                   \
        local_sq += v0 * v0 + v1 * v1 + v2 * v2 + v3 * v3;                          \
    }                                                                               \
    float sg_val = simd_sum(local_sq);                                              \
    if (lane == 0) sg_buf[sg] = sg_val;                                             \
    threadgroup_barrier(mem_flags::mem_threadgroup);                                \
    float total_sq = simd_sum((lane < 8) ? sg_buf[lane] : 0.0f);                    \
    float inv_rms = rsqrt(total_sq / float(D_MODEL) + p.eps);                       \
    for (uint kb = sg; kb < N_B128; kb += 8) {                                      \
        uint off = kb * 128 + lane * 4;                                             \
        float v0 = rot_buf[off + 0] * inv_rms * float(weight[off + 0]);             \
        float v1 = rot_buf[off + 1] * inv_rms * float(weight[off + 1]);             \
        float v2 = rot_buf[off + 2] * inv_rms * float(weight[off + 2]);             \
        float v3 = rot_buf[off + 3] * inv_rms * float(weight[off + 3]);             \
        fwht128_simdgroup(v0, v1, v2, v3, lane);                                    \
        rot_buf[off + 0] = v0; rot_buf[off + 1] = v1;                               \
        rot_buf[off + 2] = v2; rot_buf[off + 3] = v3;                               \
    }                                                                               \
    threadgroup_barrier(mem_flags::mem_threadgroup);                                \
    float local_max = 0.0f;                                                         \
    if constexpr (D_MODEL == 1024) {                                                \
        for (uint i = tid; i < 128; i += 256) {                                     \
            float a0 = rot_buf[0*128+i], a1 = rot_buf[1*128+i], a2 = rot_buf[2*128+i], a3 = rot_buf[3*128+i]; \
            float a4 = rot_buf[4*128+i], a5 = rot_buf[5*128+i], a6 = rot_buf[6*128+i], a7 = rot_buf[7*128+i]; \
            fwht4_inplace(a0, a1, a2, a3);                                          \
            fwht4_inplace(a4, a5, a6, a7);                                          \
            constexpr float isq2 = 0.7071067811865475f;                             \
            float b0 = (a0+a4)*isq2, b4 = (a0-a4)*isq2;                             \
            float b1 = (a1+a5)*isq2, b5 = (a1-a5)*isq2;                             \
            float b2 = (a2+a6)*isq2, b6 = (a2-a6)*isq2;                             \
            float b3 = (a3+a7)*isq2, b7 = (a3-a7)*isq2;                             \
            rot_buf[0*128+i] = b0; rot_buf[1*128+i] = b1; rot_buf[2*128+i] = b2; rot_buf[3*128+i] = b3; \
            rot_buf[4*128+i] = b4; rot_buf[5*128+i] = b5; rot_buf[6*128+i] = b6; rot_buf[7*128+i] = b7; \
            float m0 = max(max(abs(b0), abs(b1)), max(abs(b2), abs(b3)));           \
            float m1 = max(max(abs(b4), abs(b5)), max(abs(b6), abs(b7)));           \
            local_max = max(local_max, max(m0, m1));                                \
        }                                                                           \
    } else if constexpr (D_MODEL == 2048) {                                         \
        uint half_id = lane >> 4;                                                   \
        uint b16 = lane & 15;                                                       \
        for (uint j0 = sg * 2; j0 < 128; j0 += 16) {                                \
            uint j = j0 + half_id;                                                  \
            float v = rot_buf[b16 * 128 + j];                                       \
            fwht16_sublanes(v, lane);                                               \
            rot_buf[b16 * 128 + j] = v;                                             \
            local_max = max(local_max, abs(v));                                     \
        }                                                                           \
    } else if constexpr (D_MODEL == 2560) {                                         \
        for (uint p_i = tid; p_i < 5 * 128; p_i += 256) {                           \
            uint blk = p_i / 128; uint j = p_i - blk * 128; uint base = blk * 512 + j; \
            float a0 = rot_buf[base+0*128], a1 = rot_buf[base+1*128];               \
            float a2 = rot_buf[base+2*128], a3 = rot_buf[base+3*128];               \
            fwht4_inplace(a0, a1, a2, a3);                                          \
            rot_buf[base+0*128] = a0; rot_buf[base+1*128] = a1;                     \
            rot_buf[base+2*128] = a2; rot_buf[base+3*128] = a3;                     \
        }                                                                           \
        threadgroup_barrier(mem_flags::mem_threadgroup);                            \
        for (uint i = tid; i < 512; i += 256) {                                     \
            float x0 = rot_buf[0*512+i], x1 = rot_buf[1*512+i], x2 = rot_buf[2*512+i]; \
            float x3 = rot_buf[3*512+i], x4 = rot_buf[4*512+i];                     \
            dht5_inplace(x0, x1, x2, x3, x4);                                       \
            rot_buf[0*512+i] = x0; rot_buf[1*512+i] = x1; rot_buf[2*512+i] = x2;    \
            rot_buf[3*512+i] = x3; rot_buf[4*512+i] = x4;                           \
            float m = max(max(abs(x0), abs(x1)), max(max(abs(x2), abs(x3)), abs(x4))); \
            local_max = max(local_max, m);                                          \
        }                                                                           \
    } else if constexpr (D_MODEL == 4096) {                                         \
        for (uint j = sg; j < 128; j += 8) {                                        \
            float v = rot_buf[lane * 128 + j];                                      \
            fwht32_lanes(v, lane);                                                  \
            rot_buf[lane * 128 + j] = v;                                            \
            local_max = max(local_max, abs(v));                                     \
        }                                                                           \
    }                                                                               \
    float sg_max = simd_max(local_max);                                             \
    if (lane == 0) sg_buf[sg] = sg_max;                                             \
    threadgroup_barrier(mem_flags::mem_threadgroup);                                \
    float row_max = simd_max((lane < 8) ? sg_buf[lane] : 0.0f);                     \
    float scale = max(row_max / 127.0f, 1e-8f);                                     \
    float inv_s = 1.0f / scale;                                                     \
    if (tid == 0) sx[t] = scale;                                                    \
    device char4* q4 = reinterpret_cast<device char4*>(q_out);                      \
    for (uint i4 = tid; i4 < D_MODEL / 4; i4 += 256) {                              \
        uint i = i4 * 4;                                                            \
        q4[row4 + i4] = char4(                                                      \
            int8_t(clamp(rint(rot_buf[i + 0] * inv_s), -127.0f, 127.0f)),           \
            int8_t(clamp(rint(rot_buf[i + 1] * inv_s), -127.0f, 127.0f)),           \
            int8_t(clamp(rint(rot_buf[i + 2] * inv_s), -127.0f, 127.0f)),           \
            int8_t(clamp(rint(rot_buf[i + 3] * inv_s), -127.0f, 127.0f))            \
        );                                                                          \
    }                                                                               \
}                                                                                   \
kernel void add_rmsnorm_rot_bf16_##D_MODEL(                                         \
    device const bfloat* x [[buffer(0)]],                                           \
    device const bfloat* res [[buffer(1)]],                                         \
    device const bfloat* weight [[buffer(2)]],                                      \
    device bfloat* h_out [[buffer(3)]],                                             \
    device bfloat* r_out [[buffer(4)]],                                             \
    constant NormParams& p [[buffer(5)]],                                           \
    uint t [[threadgroup_position_in_grid]],                                        \
    uint tid [[thread_index_in_threadgroup]],                                       \
    uint lane [[thread_index_in_simdgroup]],                                        \
    uint sg [[simdgroup_index_in_threadgroup]]                                      \
) {                                                                                 \
    if (t >= p.t_len) return;                                                       \
    constexpr uint N_B128 = D_MODEL / 128;                                          \
    threadgroup float sg_buf[8];                                                    \
    threadgroup float rot_buf[D_MODEL];                                             \
    device bfloat4* h4 = reinterpret_cast<device bfloat4*>(h_out);                  \
    uint row4 = t * (D_MODEL / 4);                                                  \
    uint row_base = t * D_MODEL;                                                    \
    float local_sq = 0.0f;                                                          \
    for (uint i4 = tid; i4 < D_MODEL / 4; i4 += 256) {                              \
        uint i = i4 * 4;                                                            \
        uint idx = row_base + i;                                                    \
        float v0 = float(x[idx + 0]) + (p.has_res ? float(res[idx + 0]) : 0.0f);    \
        float v1 = float(x[idx + 1]) + (p.has_res ? float(res[idx + 1]) : 0.0f);    \
        float v2 = float(x[idx + 2]) + (p.has_res ? float(res[idx + 2]) : 0.0f);    \
        float v3 = float(x[idx + 3]) + (p.has_res ? float(res[idx + 3]) : 0.0f);    \
        if (p.has_res) {                                                            \
            h4[row4 + i4] = bfloat4(bfloat(v0), bfloat(v1), bfloat(v2), bfloat(v3));\
        }                                                                           \
        rot_buf[i + 0] = v0; rot_buf[i + 1] = v1;                                   \
        rot_buf[i + 2] = v2; rot_buf[i + 3] = v3;                                   \
        local_sq += v0 * v0 + v1 * v1 + v2 * v2 + v3 * v3;                          \
    }                                                                               \
    float sg_val = simd_sum(local_sq);                                              \
    if (lane == 0) sg_buf[sg] = sg_val;                                             \
    threadgroup_barrier(mem_flags::mem_threadgroup);                                \
    float total_sq = simd_sum((lane < 8) ? sg_buf[lane] : 0.0f);                    \
    float inv_rms = rsqrt(total_sq / float(D_MODEL) + p.eps);                       \
    for (uint kb = sg; kb < N_B128; kb += 8) {                                      \
        uint off = kb * 128 + lane * 4;                                             \
        float v0 = rot_buf[off + 0] * inv_rms * float(weight[off + 0]);             \
        float v1 = rot_buf[off + 1] * inv_rms * float(weight[off + 1]);             \
        float v2 = rot_buf[off + 2] * inv_rms * float(weight[off + 2]);             \
        float v3 = rot_buf[off + 3] * inv_rms * float(weight[off + 3]);             \
        fwht128_simdgroup(v0, v1, v2, v3, lane);                                    \
        rot_buf[off + 0] = v0; rot_buf[off + 1] = v1;                               \
        rot_buf[off + 2] = v2; rot_buf[off + 3] = v3;                               \
    }                                                                               \
    threadgroup_barrier(mem_flags::mem_threadgroup);                                \
    if constexpr (D_MODEL == 1024) {                                                \
        for (uint i = tid; i < 128; i += 256) {                                     \
            float a0 = rot_buf[0*128+i], a1 = rot_buf[1*128+i], a2 = rot_buf[2*128+i], a3 = rot_buf[3*128+i]; \
            float a4 = rot_buf[4*128+i], a5 = rot_buf[5*128+i], a6 = rot_buf[6*128+i], a7 = rot_buf[7*128+i]; \
            fwht4_inplace(a0, a1, a2, a3); fwht4_inplace(a4, a5, a6, a7);           \
            constexpr float isq2 = 0.7071067811865475f;                             \
            rot_buf[0*128+i] = (a0+a4)*isq2; rot_buf[4*128+i] = (a0-a4)*isq2;       \
            rot_buf[1*128+i] = (a1+a5)*isq2; rot_buf[5*128+i] = (a1-a5)*isq2;       \
            rot_buf[2*128+i] = (a2+a6)*isq2; rot_buf[6*128+i] = (a2-a6)*isq2;       \
            rot_buf[3*128+i] = (a3+a7)*isq2; rot_buf[7*128+i] = (a3-a7)*isq2;       \
        }                                                                           \
    } else if constexpr (D_MODEL == 2048) {                                         \
        uint half_id = lane >> 4;                                                   \
        uint b16 = lane & 15;                                                       \
        for (uint j0 = sg * 2; j0 < 128; j0 += 16) {                                \
            uint j = j0 + half_id;                                                  \
            float v = rot_buf[b16 * 128 + j];                                       \
            fwht16_sublanes(v, lane);                                               \
            rot_buf[b16 * 128 + j] = v;                                             \
        }                                                                           \
    } else if constexpr (D_MODEL == 2560) {                                         \
        for (uint p_i = tid; p_i < 5 * 128; p_i += 256) {                           \
            uint blk = p_i / 128; uint j = p_i - blk * 128; uint base = blk * 512 + j; \
            float a0 = rot_buf[base+0*128], a1 = rot_buf[base+1*128];               \
            float a2 = rot_buf[base+2*128], a3 = rot_buf[base+3*128];               \
            fwht4_inplace(a0, a1, a2, a3);                                          \
            rot_buf[base+0*128] = a0; rot_buf[base+1*128] = a1;                     \
            rot_buf[base+2*128] = a2; rot_buf[base+3*128] = a3;                     \
        }                                                                           \
        threadgroup_barrier(mem_flags::mem_threadgroup);                            \
        for (uint i = tid; i < 512; i += 256) {                                     \
            float x0 = rot_buf[0*512+i], x1 = rot_buf[1*512+i], x2 = rot_buf[2*512+i]; \
            float x3 = rot_buf[3*512+i], x4 = rot_buf[4*512+i];                     \
            dht5_inplace(x0, x1, x2, x3, x4);                                       \
            rot_buf[0*512+i] = x0; rot_buf[1*512+i] = x1; rot_buf[2*512+i] = x2;    \
            rot_buf[3*512+i] = x3; rot_buf[4*512+i] = x4;                           \
        }                                                                           \
    } else if constexpr (D_MODEL == 4096) {                                         \
        for (uint j = sg; j < 128; j += 8) {                                        \
            float v = rot_buf[lane * 128 + j];                                      \
            fwht32_lanes(v, lane);                                                  \
            rot_buf[lane * 128 + j] = v;                                            \
        }                                                                           \
    }                                                                               \
    threadgroup_barrier(mem_flags::mem_threadgroup);                                \
    device bfloat4* r4 = reinterpret_cast<device bfloat4*>(r_out);                  \
    for (uint i4 = tid; i4 < D_MODEL / 4; i4 += 256) {                              \
        uint i = i4 * 4;                                                            \
        r4[row4 + i4] = bfloat4(bfloat(rot_buf[i+0]), bfloat(rot_buf[i+1]), bfloat(rot_buf[i+2]), bfloat(rot_buf[i+3])); \
    }                                                                               \
}

DEFINE_ADD_RMSNORM_ROT_KERNELS(1024)
DEFINE_ADD_RMSNORM_ROT_KERNELS(2048)
DEFINE_ADD_RMSNORM_ROT_KERNELS(2560)
DEFINE_ADD_RMSNORM_ROT_KERNELS(4096)

// ---------------------------------------------------------------------------
// Fused SDPA-Unpack + Full-Row Hadamard + Q8 (H_Q = 8, 16, 32 with head_dim=128)
// ---------------------------------------------------------------------------

#define DEFINE_SDPA_UNPACK_ROT_Q8(H_Q_CONST)                                        \
kernel void sdpa_unpack_rot_q8_##H_Q_CONST(                                         \
    device const bfloat* ob [[buffer(0)]],                                          \
    device const int32_t* map_bl [[buffer(1)]],                                     \
    device int8_t* q_out [[buffer(2)]],                                             \
    device float* sx [[buffer(3)]],                                                 \
    constant UnpackRotParams& p [[buffer(4)]],                                      \
    uint t [[threadgroup_position_in_grid]],                                        \
    uint tid [[thread_index_in_threadgroup]],                                       \
    uint lane [[thread_index_in_simdgroup]],                                        \
    uint sg [[simdgroup_index_in_threadgroup]]                                      \
) {                                                                                 \
    if (t >= p.t_b) return;                                                         \
    constexpr uint TOTAL_D = H_Q_CONST * 128;                                       \
    threadgroup float sg_buf[8];                                                    \
    threadgroup float rot_buf[TOTAL_D];                                             \
    uint bl = uint(map_bl[t]);                                                      \
    uint b = bl / p.seq_l;                                                          \
    uint l = bl - b * p.seq_l;                                                      \
    for (uint h = sg; h < H_Q_CONST; h += 8) {                                      \
        uint in_base = ((b * H_Q_CONST + h) * p.seq_l + l) * 128 + lane * 4;        \
        float v0 = float(ob[in_base + 0]);                                          \
        float v1 = float(ob[in_base + 1]);                                          \
        float v2 = float(ob[in_base + 2]);                                          \
        float v3 = float(ob[in_base + 3]);                                          \
        fwht128_simdgroup(v0, v1, v2, v3, lane);                                    \
        uint roff = h * 128 + lane * 4;                                             \
        rot_buf[roff + 0] = v0; rot_buf[roff + 1] = v1;                             \
        rot_buf[roff + 2] = v2; rot_buf[roff + 3] = v3;                             \
    }                                                                               \
    threadgroup_barrier(mem_flags::mem_threadgroup);                                \
    float local_max = 0.0f;                                                         \
    if constexpr (H_Q_CONST == 32) {                                                \
        for (uint j = sg; j < 128; j += 8) {                                        \
            float v = rot_buf[lane * 128 + j];                                      \
            fwht32_lanes(v, lane);                                                  \
            rot_buf[lane * 128 + j] = v;                                            \
            local_max = max(local_max, abs(v));                                     \
        }                                                                           \
    } else if constexpr (H_Q_CONST == 16) {                                         \
        uint half_id = lane >> 4;                                                   \
        uint h = lane & 15;                                                         \
        for (uint j0 = sg * 2; j0 < 128; j0 += 16) {                                \
            uint j = j0 + half_id;                                                  \
            float v = rot_buf[h * 128 + j];                                         \
            fwht16_sublanes(v, lane);                                               \
            rot_buf[h * 128 + j] = v;                                               \
            local_max = max(local_max, abs(v));                                     \
        }                                                                           \
    } else if constexpr (H_Q_CONST == 8) {                                          \
        uint q_id = lane >> 3;                                                      \
        uint h = lane & 7;                                                          \
        for (uint j0 = sg * 4; j0 < 128; j0 += 32) {                                \
            uint j = j0 + q_id;                                                     \
            float v = rot_buf[h * 128 + j];                                         \
            fwht8_sublanes(v, lane);                                                \
            rot_buf[h * 128 + j] = v;                                               \
            local_max = max(local_max, abs(v));                                     \
        }                                                                           \
    }                                                                               \
    float sg_max = simd_max(local_max);                                             \
    if (lane == 0) sg_buf[sg] = sg_max;                                             \
    threadgroup_barrier(mem_flags::mem_threadgroup);                                \
    float row_max = simd_max((lane < 8) ? sg_buf[lane] : 0.0f);                     \
    float scale = max(row_max / 127.0f, 1e-8f);                                     \
    float inv_s = 1.0f / scale;                                                     \
    uint out_t = p.out_tok_offset + t;                                              \
    if (tid == 0) sx[out_t] = scale;                                                \
    device char4* q4 = reinterpret_cast<device char4*>(q_out);                      \
    uint out4_row = out_t * (TOTAL_D / 4);                                          \
    for (uint i4 = tid; i4 < TOTAL_D / 4; i4 += 256) {                              \
        uint i = i4 * 4;                                                            \
        q4[out4_row + i4] = char4(                                                  \
            int8_t(clamp(rint(rot_buf[i + 0] * inv_s), -127.0f, 127.0f)),           \
            int8_t(clamp(rint(rot_buf[i + 1] * inv_s), -127.0f, 127.0f)),           \
            int8_t(clamp(rint(rot_buf[i + 2] * inv_s), -127.0f, 127.0f)),           \
            int8_t(clamp(rint(rot_buf[i + 3] * inv_s), -127.0f, 127.0f))            \
        );                                                                          \
    }                                                                               \
}

DEFINE_SDPA_UNPACK_ROT_Q8(8)
DEFINE_SDPA_UNPACK_ROT_Q8(16)
DEFINE_SDPA_UNPACK_ROT_Q8(32)

// ---------------------------------------------------------------------------
// Power-of-2 Full-Row Hadamard Rotation in BF16 (D = 1024, 2048, 4096)
// ---------------------------------------------------------------------------

#define DEFINE_ROT_BF16_POW2(D_DIM)                                                 \
kernel void rot_bf16_pow2_##D_DIM(                                                  \
    device const bfloat* x [[buffer(0)]],                                           \
    device bfloat* r_out [[buffer(1)]],                                             \
    constant GatherParams& p [[buffer(2)]],                                         \
    uint t [[threadgroup_position_in_grid]],                                        \
    uint tid [[thread_index_in_threadgroup]],                                       \
    uint lane [[thread_index_in_simdgroup]],                                        \
    uint sg [[simdgroup_index_in_threadgroup]]                                      \
) {                                                                                 \
    if (t >= p.n_rows) return;                                                      \
    constexpr uint N_B128 = D_DIM / 128;                                            \
    threadgroup float rot_buf[D_DIM];                                               \
    uint row_base = t * D_DIM;                                                      \
    for (uint kb = sg; kb < N_B128; kb += 8) {                                      \
        uint off = kb * 128 + lane * 4;                                             \
        uint idx = row_base + off;                                                  \
        float v0 = float(x[idx+0]), v1 = float(x[idx+1]), v2 = float(x[idx+2]), v3 = float(x[idx+3]); \
        fwht128_simdgroup(v0, v1, v2, v3, lane);                                    \
        rot_buf[off+0] = v0; rot_buf[off+1] = v1; rot_buf[off+2] = v2; rot_buf[off+3] = v3; \
    }                                                                               \
    threadgroup_barrier(mem_flags::mem_threadgroup);                                \
    if constexpr (D_DIM == 4096) {                                                  \
        for (uint j = sg; j < 128; j += 8) {                                        \
            float v = rot_buf[lane * 128 + j];                                      \
            fwht32_lanes(v, lane);                                                  \
            rot_buf[lane * 128 + j] = v;                                            \
        }                                                                           \
    } else if constexpr (D_DIM == 2048) {                                           \
        uint half_id = lane >> 4;                                                   \
        uint h = lane & 15;                                                         \
        for (uint j0 = sg * 2; j0 < 128; j0 += 16) {                                \
            uint j = j0 + half_id;                                                  \
            float v = rot_buf[h * 128 + j];                                         \
            fwht16_sublanes(v, lane);                                               \
            rot_buf[h * 128 + j] = v;                                               \
        }                                                                           \
    } else if constexpr (D_DIM == 1024) {                                           \
        uint q_id = lane >> 3;                                                      \
        uint h = lane & 7;                                                          \
        for (uint j0 = sg * 4; j0 < 128; j0 += 32) {                                \
            uint j = j0 + q_id;                                                     \
            float v = rot_buf[h * 128 + j];                                         \
            fwht8_sublanes(v, lane);                                                \
            rot_buf[h * 128 + j] = v;                                               \
        }                                                                           \
    }                                                                               \
    threadgroup_barrier(mem_flags::mem_threadgroup);                                \
    device bfloat4* r4 = reinterpret_cast<device bfloat4*>(r_out);                  \
    uint row4 = t * (D_DIM / 4);                                                    \
    for (uint i4 = tid; i4 < D_DIM / 4; i4 += 256) {                                \
        uint i = i4 * 4;                                                            \
        r4[row4 + i4] = bfloat4(bfloat(rot_buf[i+0]), bfloat(rot_buf[i+1]), bfloat(rot_buf[i+2]), bfloat(rot_buf[i+3])); \
    }                                                                               \
}

DEFINE_ROT_BF16_POW2(1024)
DEFINE_ROT_BF16_POW2(2048)
DEFINE_ROT_BF16_POW2(4096)

// ---------------------------------------------------------------------------
// Fused SwiGLU + Full-Row Orthogonal Rotation + Q8 / BF16 (3072, 6144, 9728, 12288)
// ---------------------------------------------------------------------------

kernel void swiglu_3072_q8(
    device const bfloat* gu [[buffer(0)]],
    device int8_t* q_out [[buffer(1)]],
    device float* sx [[buffer(2)]],
    constant SwiGluParams& p [[buffer(3)]],
    uint t [[threadgroup_position_in_grid]],
    uint tid [[thread_index_in_threadgroup]],
    uint lane [[thread_index_in_simdgroup]],
    uint sg [[simdgroup_index_in_threadgroup]]
) {
    if (t >= p.t_len) return;
    threadgroup float sg_buf[8];
    threadgroup float rot_buf[3072];
    uint g_row = t * 6144;
    uint u_row = g_row + 3072;
    for (uint kb = sg; kb < 24; kb += 8) {
        uint off = kb * 128 + lane * 4;
        float g0 = float(gu[g_row+off+0]), u0 = float(gu[u_row+off+0]);
        float g1 = float(gu[g_row+off+1]), u1 = float(gu[u_row+off+1]);
        float g2 = float(gu[g_row+off+2]), u2 = float(gu[u_row+off+2]);
        float g3 = float(gu[g_row+off+3]), u3 = float(gu[u_row+off+3]);
        float v0 = (g0 / (1.0f + exp(clamp(-g0, -80.0f, 80.0f)))) * u0;
        float v1 = (g1 / (1.0f + exp(clamp(-g1, -80.0f, 80.0f)))) * u1;
        float v2 = (g2 / (1.0f + exp(clamp(-g2, -80.0f, 80.0f)))) * u2;
        float v3 = (g3 / (1.0f + exp(clamp(-g3, -80.0f, 80.0f)))) * u3;
        fwht128_simdgroup(v0, v1, v2, v3, lane);
        rot_buf[off+0] = v0; rot_buf[off+1] = v1; rot_buf[off+2] = v2; rot_buf[off+3] = v3;
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    for (uint pi = tid; pi < 3 * 128; pi += 256) {
        uint blk = pi / 128; uint i = pi - blk * 128; uint base = blk * 1024;
        float a0 = rot_buf[base+0*128+i], a1 = rot_buf[base+1*128+i], a2 = rot_buf[base+2*128+i], a3 = rot_buf[base+3*128+i];
        float a4 = rot_buf[base+4*128+i], a5 = rot_buf[base+5*128+i], a6 = rot_buf[base+6*128+i], a7 = rot_buf[base+7*128+i];
        fwht4_inplace(a0, a1, a2, a3); fwht4_inplace(a4, a5, a6, a7);
        constexpr float isq2 = 0.7071067811865475f;
        rot_buf[base+0*128+i] = (a0+a4)*isq2; rot_buf[base+4*128+i] = (a0-a4)*isq2;
        rot_buf[base+1*128+i] = (a1+a5)*isq2; rot_buf[base+5*128+i] = (a1-a5)*isq2;
        rot_buf[base+2*128+i] = (a2+a6)*isq2; rot_buf[base+6*128+i] = (a2-a6)*isq2;
        rot_buf[base+3*128+i] = (a3+a7)*isq2; rot_buf[base+7*128+i] = (a3-a7)*isq2;
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    float local_max = 0.0f;
    for (uint i = tid; i < 1024; i += 256) {
        float x0 = rot_buf[0*1024+i], x1 = rot_buf[1*1024+i], x2 = rot_buf[2*1024+i];
        dht3_inplace(x0, x1, x2);
        rot_buf[0*1024+i] = x0; rot_buf[1*1024+i] = x1; rot_buf[2*1024+i] = x2;
        local_max = max(local_max, max(abs(x0), max(abs(x1), abs(x2))));
    }
    float sg_max = simd_max(local_max);
    if (lane == 0) sg_buf[sg] = sg_max;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    float row_max = simd_max((lane < 8) ? sg_buf[lane] : 0.0f);
    float scale = max(row_max / 127.0f, 1e-8f);
    float inv_s = 1.0f / scale;
    if (tid == 0) sx[t] = scale;
    device char4* q4 = reinterpret_cast<device char4*>(q_out);
    uint o4_row = t * 768;
    for (uint i4 = tid; i4 < 768; i4 += 256) {
        uint i = i4 * 4;
        q4[o4_row + i4] = char4(
            int8_t(clamp(rint(rot_buf[i+0]*inv_s), -127.0f, 127.0f)),
            int8_t(clamp(rint(rot_buf[i+1]*inv_s), -127.0f, 127.0f)),
            int8_t(clamp(rint(rot_buf[i+2]*inv_s), -127.0f, 127.0f)),
            int8_t(clamp(rint(rot_buf[i+3]*inv_s), -127.0f, 127.0f))
        );
    }
}

kernel void swiglu_3072_bf16(
    device const bfloat* gu [[buffer(0)]],
    device bfloat* r_out [[buffer(1)]],
    constant SwiGluParams& p [[buffer(2)]],
    uint t [[threadgroup_position_in_grid]],
    uint tid [[thread_index_in_threadgroup]],
    uint lane [[thread_index_in_simdgroup]],
    uint sg [[simdgroup_index_in_threadgroup]]
) {
    if (t >= p.t_len) return;
    threadgroup float rot_buf[3072];
    uint g_row = t * 6144; uint u_row = g_row + 3072; uint o_row = t * 3072;
    for (uint kb = sg; kb < 24; kb += 8) {
        uint off = kb * 128 + lane * 4;
        float g0 = float(gu[g_row+off+0]), u0 = float(gu[u_row+off+0]);
        float g1 = float(gu[g_row+off+1]), u1 = float(gu[u_row+off+1]);
        float g2 = float(gu[g_row+off+2]), u2 = float(gu[u_row+off+2]);
        float g3 = float(gu[g_row+off+3]), u3 = float(gu[u_row+off+3]);
        float v0 = (g0 / (1.0f + exp(clamp(-g0, -80.0f, 80.0f)))) * u0;
        float v1 = (g1 / (1.0f + exp(clamp(-g1, -80.0f, 80.0f)))) * u1;
        float v2 = (g2 / (1.0f + exp(clamp(-g2, -80.0f, 80.0f)))) * u2;
        float v3 = (g3 / (1.0f + exp(clamp(-g3, -80.0f, 80.0f)))) * u3;
        fwht128_simdgroup(v0, v1, v2, v3, lane);
        rot_buf[off+0] = v0; rot_buf[off+1] = v1; rot_buf[off+2] = v2; rot_buf[off+3] = v3;
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    for (uint pi = tid; pi < 3 * 128; pi += 256) {
        uint blk = pi / 128; uint i = pi - blk * 128; uint base = blk * 1024;
        float a0 = rot_buf[base+0*128+i], a1 = rot_buf[base+1*128+i], a2 = rot_buf[base+2*128+i], a3 = rot_buf[base+3*128+i];
        float a4 = rot_buf[base+4*128+i], a5 = rot_buf[base+5*128+i], a6 = rot_buf[base+6*128+i], a7 = rot_buf[base+7*128+i];
        fwht4_inplace(a0, a1, a2, a3); fwht4_inplace(a4, a5, a6, a7);
        constexpr float isq2 = 0.7071067811865475f;
        rot_buf[base+0*128+i] = (a0+a4)*isq2; rot_buf[base+4*128+i] = (a0-a4)*isq2;
        rot_buf[base+1*128+i] = (a1+a5)*isq2; rot_buf[base+5*128+i] = (a1-a5)*isq2;
        rot_buf[base+2*128+i] = (a2+a6)*isq2; rot_buf[base+6*128+i] = (a2-a6)*isq2;
        rot_buf[base+3*128+i] = (a3+a7)*isq2; rot_buf[base+7*128+i] = (a3-a7)*isq2;
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    for (uint i = tid; i < 1024; i += 256) {
        float x0 = rot_buf[0*1024+i], x1 = rot_buf[1*1024+i], x2 = rot_buf[2*1024+i];
        dht3_inplace(x0, x1, x2);
        r_out[o_row+0*1024+i] = bfloat(x0); r_out[o_row+1*1024+i] = bfloat(x1); r_out[o_row+2*1024+i] = bfloat(x2);
    }
}

kernel void swiglu_9728_q8(
    device const bfloat* gu [[buffer(0)]],
    device int8_t* q_out [[buffer(1)]],
    device float* sx [[buffer(2)]],
    constant SwiGluParams& p [[buffer(3)]],
    uint t [[threadgroup_position_in_grid]],
    uint tid [[thread_index_in_threadgroup]],
    uint lane [[thread_index_in_simdgroup]],
    uint sg [[simdgroup_index_in_threadgroup]]
) {
    if (t >= p.t_len) return;
    threadgroup float sg_buf[8];
    threadgroup bfloat rot_buf[9728];
    uint g_row = t * 19456;
    uint u_row = g_row + 9728;
    for (uint kb = sg; kb < 76; kb += 8) {
        uint off = kb * 128 + lane * 4;
        float g0 = float(gu[g_row+off+0]), u0 = float(gu[u_row+off+0]);
        float g1 = float(gu[g_row+off+1]), u1 = float(gu[u_row+off+1]);
        float g2 = float(gu[g_row+off+2]), u2 = float(gu[u_row+off+2]);
        float g3 = float(gu[g_row+off+3]), u3 = float(gu[u_row+off+3]);
        float v0 = (g0 / (1.0f + exp(clamp(-g0, -80.0f, 80.0f)))) * u0;
        float v1 = (g1 / (1.0f + exp(clamp(-g1, -80.0f, 80.0f)))) * u1;
        float v2 = (g2 / (1.0f + exp(clamp(-g2, -80.0f, 80.0f)))) * u2;
        float v3 = (g3 / (1.0f + exp(clamp(-g3, -80.0f, 80.0f)))) * u3;
        fwht128_simdgroup(v0, v1, v2, v3, lane);
        rot_buf[off+0] = bfloat(v0); rot_buf[off+1] = bfloat(v1);
        rot_buf[off+2] = bfloat(v2); rot_buf[off+3] = bfloat(v3);
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    for (uint pi = tid; pi < 19 * 128; pi += 256) {
        uint blk = pi / 128; uint j = pi - blk * 128; uint base = blk * 512 + j;
        float a0 = float(rot_buf[base+0*128]), a1 = float(rot_buf[base+1*128]);
        float a2 = float(rot_buf[base+2*128]), a3 = float(rot_buf[base+3*128]);
        fwht4_inplace(a0, a1, a2, a3);
        rot_buf[base+0*128] = bfloat(a0); rot_buf[base+1*128] = bfloat(a1);
        rot_buf[base+2*128] = bfloat(a2); rot_buf[base+3*128] = bfloat(a3);
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    float local_max = 0.0f;
    for (uint j = tid; j < 512; j += 256) {
        float x0 = float(rot_buf[j]);
        float ev[9], od[9];
        float sum_e = x0;
        #pragma clang loop unroll(full)
        for (uint b = 1; b <= 9; ++b) {
            float xp = float(rot_buf[b * 512 + j]);
            float xm = float(rot_buf[(19 - b) * 512 + j]);
            float e = xp + xm;
            ev[b - 1] = e;
            od[b - 1] = xp - xm;
            sum_e += e;
        }
        float y0 = DHT19_COS[0] * sum_e;
        rot_buf[j] = bfloat(y0);
        local_max = max(local_max, abs(y0));
        float c0x0 = DHT19_COS[0] * x0;
        #pragma clang loop unroll(full)
        for (uint a = 1; a <= 9; ++a) {
            float cs = c0x0;
            float ss = 0.0f;
            uint idx = a;
            #pragma clang loop unroll(full)
            for (uint b = 0; b < 9; ++b) {
                cs += DHT19_COS[idx] * ev[b];
                ss += DHT19_SIN[idx] * od[b];
                idx += a;
                if (idx >= 19) idx -= 19;
            }
            float yp = cs + ss;
            float ym = cs - ss;
            rot_buf[a * 512 + j] = bfloat(yp);
            rot_buf[(19 - a) * 512 + j] = bfloat(ym);
            local_max = max(local_max, max(abs(yp), abs(ym)));
        }
    }
    float sg_max = simd_max(local_max);
    if (lane == 0) sg_buf[sg] = sg_max;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    float row_max = simd_max((lane < 8) ? sg_buf[lane] : 0.0f);
    float scale = max(row_max / 127.0f, 1e-8f);
    float inv_s = 1.0f / scale;
    if (tid == 0) sx[t] = scale;
    device char4* q4 = reinterpret_cast<device char4*>(q_out);
    uint o4_row = t * 2432;
    for (uint i4 = tid; i4 < 2432; i4 += 256) {
        uint i = i4 * 4;
        q4[o4_row + i4] = char4(
            int8_t(clamp(rint(float(rot_buf[i+0])*inv_s), -127.0f, 127.0f)),
            int8_t(clamp(rint(float(rot_buf[i+1])*inv_s), -127.0f, 127.0f)),
            int8_t(clamp(rint(float(rot_buf[i+2])*inv_s), -127.0f, 127.0f)),
            int8_t(clamp(rint(float(rot_buf[i+3])*inv_s), -127.0f, 127.0f))
        );
    }
}

kernel void swiglu_9728_bf16(
    device const bfloat* gu [[buffer(0)]],
    device bfloat* r_out [[buffer(1)]],
    constant SwiGluParams& p [[buffer(2)]],
    uint t [[threadgroup_position_in_grid]],
    uint tid [[thread_index_in_threadgroup]],
    uint lane [[thread_index_in_simdgroup]],
    uint sg [[simdgroup_index_in_threadgroup]]
) {
    if (t >= p.t_len) return;
    threadgroup bfloat rot_buf[9728];
    uint g_row = t * 19456; uint u_row = g_row + 9728; uint o_row = t * 9728;
    for (uint kb = sg; kb < 76; kb += 8) {
        uint off = kb * 128 + lane * 4;
        float g0 = float(gu[g_row+off+0]), u0 = float(gu[u_row+off+0]);
        float g1 = float(gu[g_row+off+1]), u1 = float(gu[u_row+off+1]);
        float g2 = float(gu[g_row+off+2]), u2 = float(gu[u_row+off+2]);
        float g3 = float(gu[g_row+off+3]), u3 = float(gu[u_row+off+3]);
        float v0 = (g0 / (1.0f + exp(clamp(-g0, -80.0f, 80.0f)))) * u0;
        float v1 = (g1 / (1.0f + exp(clamp(-g1, -80.0f, 80.0f)))) * u1;
        float v2 = (g2 / (1.0f + exp(clamp(-g2, -80.0f, 80.0f)))) * u2;
        float v3 = (g3 / (1.0f + exp(clamp(-g3, -80.0f, 80.0f)))) * u3;
        fwht128_simdgroup(v0, v1, v2, v3, lane);
        rot_buf[off+0] = bfloat(v0); rot_buf[off+1] = bfloat(v1);
        rot_buf[off+2] = bfloat(v2); rot_buf[off+3] = bfloat(v3);
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    for (uint pi = tid; pi < 19 * 128; pi += 256) {
        uint blk = pi / 128; uint j = pi - blk * 128; uint base = blk * 512 + j;
        float a0 = float(rot_buf[base+0*128]), a1 = float(rot_buf[base+1*128]);
        float a2 = float(rot_buf[base+2*128]), a3 = float(rot_buf[base+3*128]);
        fwht4_inplace(a0, a1, a2, a3);
        rot_buf[base+0*128] = bfloat(a0); rot_buf[base+1*128] = bfloat(a1);
        rot_buf[base+2*128] = bfloat(a2); rot_buf[base+3*128] = bfloat(a3);
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    for (uint j = tid; j < 512; j += 256) {
        float x0 = float(rot_buf[j]);
        float ev[9], od[9];
        float sum_e = x0;
        #pragma clang loop unroll(full)
        for (uint b = 1; b <= 9; ++b) {
            float xp = float(rot_buf[b * 512 + j]);
            float xm = float(rot_buf[(19 - b) * 512 + j]);
            float e = xp + xm;
            ev[b - 1] = e;
            od[b - 1] = xp - xm;
            sum_e += e;
        }
        r_out[o_row + j] = bfloat(DHT19_COS[0] * sum_e);
        float c0x0 = DHT19_COS[0] * x0;
        #pragma clang loop unroll(full)
        for (uint a = 1; a <= 9; ++a) {
            float cs = c0x0;
            float ss = 0.0f;
            uint idx = a;
            #pragma clang loop unroll(full)
            for (uint b = 0; b < 9; ++b) {
                cs += DHT19_COS[idx] * ev[b];
                ss += DHT19_SIN[idx] * od[b];
                idx += a;
                if (idx >= 19) idx -= 19;
            }
            r_out[o_row + a * 512 + j] = bfloat(cs + ss);
            r_out[o_row + (19 - a) * 512 + j] = bfloat(cs - ss);
        }
    }
}

#define DEFINE_SWIGLU_3X(INTER_DIM)                                                 \
kernel void swiglu_##INTER_DIM##_q8(                                                \
    device const bfloat* gu [[buffer(0)]],                                          \
    device int8_t* q_out [[buffer(1)]],                                             \
    device float* sx [[buffer(2)]],                                                 \
    constant SwiGluParams& p [[buffer(3)]],                                         \
    uint t [[threadgroup_position_in_grid]],                                        \
    uint tid [[thread_index_in_threadgroup]],                                       \
    uint lane [[thread_index_in_simdgroup]],                                        \
    uint sg [[simdgroup_index_in_threadgroup]]                                      \
) {                                                                                 \
    if (t >= p.t_len) return;                                                       \
    constexpr uint BLK = INTER_DIM / 3;                                             \
    constexpr uint N_B128 = INTER_DIM / 128;                                        \
    threadgroup float sg_buf[8];                                                    \
    threadgroup bfloat rot_buf[INTER_DIM];                                          \
    uint g_row = t * (INTER_DIM * 2);                                               \
    uint u_row = g_row + INTER_DIM;                                                 \
    for (uint kb = sg; kb < N_B128; kb += 8) {                                      \
        uint off = kb * 128 + lane * 4;                                             \
        float g0 = float(gu[g_row+off+0]), u0 = float(gu[u_row+off+0]);             \
        float g1 = float(gu[g_row+off+1]), u1 = float(gu[u_row+off+1]);             \
        float g2 = float(gu[g_row+off+2]), u2 = float(gu[u_row+off+2]);             \
        float g3 = float(gu[g_row+off+3]), u3 = float(gu[u_row+off+3]);             \
        float v0 = (g0 / (1.0f + exp(clamp(-g0, -80.0f, 80.0f)))) * u0;             \
        float v1 = (g1 / (1.0f + exp(clamp(-g1, -80.0f, 80.0f)))) * u1;             \
        float v2 = (g2 / (1.0f + exp(clamp(-g2, -80.0f, 80.0f)))) * u2;             \
        float v3 = (g3 / (1.0f + exp(clamp(-g3, -80.0f, 80.0f)))) * u3;             \
        fwht128_simdgroup(v0, v1, v2, v3, lane);                                    \
        rot_buf[off+0] = bfloat(v0); rot_buf[off+1] = bfloat(v1);                   \
        rot_buf[off+2] = bfloat(v2); rot_buf[off+3] = bfloat(v3);                   \
    }                                                                               \
    threadgroup_barrier(mem_flags::mem_threadgroup);                                \
    if constexpr (BLK == 2048) {                                                    \
        uint half_id = lane >> 4; uint h = lane & 15;                               \
        for (uint blk = 0; blk < 3; ++blk) {                                        \
            uint base = blk * 2048;                                                 \
            for (uint j0 = sg * 2; j0 < 128; j0 += 16) {                            \
                uint j = j0 + half_id;                                              \
                float v = float(rot_buf[base + h * 128 + j]);                       \
                fwht16_sublanes(v, lane);                                           \
                rot_buf[base + h * 128 + j] = bfloat(v);                            \
            }                                                                       \
        }                                                                           \
    } else if constexpr (BLK == 4096) {                                             \
        for (uint blk = 0; blk < 3; ++blk) {                                        \
            uint base = blk * 4096;                                                 \
            for (uint j = sg; j < 128; j += 8) {                                    \
                float v = float(rot_buf[base + lane * 128 + j]);                    \
                fwht32_lanes(v, lane);                                              \
                rot_buf[base + lane * 128 + j] = bfloat(v);                         \
            }                                                                       \
        }                                                                           \
    }                                                                               \
    threadgroup_barrier(mem_flags::mem_threadgroup);                                \
    float local_max = 0.0f;                                                         \
    for (uint i = tid; i < BLK; i += 256) {                                         \
        float x0 = float(rot_buf[0*BLK+i]), x1 = float(rot_buf[1*BLK+i]), x2 = float(rot_buf[2*BLK+i]); \
        dht3_inplace(x0, x1, x2);                                                   \
        rot_buf[0*BLK+i] = bfloat(x0); rot_buf[1*BLK+i] = bfloat(x1); rot_buf[2*BLK+i] = bfloat(x2); \
        local_max = max(local_max, max(abs(x0), max(abs(x1), abs(x2))));            \
    }                                                                               \
    float sg_max = simd_max(local_max);                                             \
    if (lane == 0) sg_buf[sg] = sg_max;                                             \
    threadgroup_barrier(mem_flags::mem_threadgroup);                                \
    float row_max = simd_max((lane < 8) ? sg_buf[lane] : 0.0f);                     \
    float scale = max(row_max / 127.0f, 1e-8f);                                     \
    float inv_s = 1.0f / scale;                                                     \
    if (tid == 0) sx[t] = scale;                                                    \
    device char4* q4 = reinterpret_cast<device char4*>(q_out);                      \
    uint o4_row = t * (INTER_DIM / 4);                                              \
    for (uint i4 = tid; i4 < INTER_DIM / 4; i4 += 256) {                            \
        uint i = i4 * 4;                                                            \
        q4[o4_row + i4] = char4(                                                    \
            int8_t(clamp(rint(float(rot_buf[i+0])*inv_s), -127.0f, 127.0f)),        \
            int8_t(clamp(rint(float(rot_buf[i+1])*inv_s), -127.0f, 127.0f)),        \
            int8_t(clamp(rint(float(rot_buf[i+2])*inv_s), -127.0f, 127.0f)),        \
            int8_t(clamp(rint(float(rot_buf[i+3])*inv_s), -127.0f, 127.0f))         \
        );                                                                          \
    }                                                                               \
}                                                                                   \
kernel void swiglu_##INTER_DIM##_bf16(                                              \
    device const bfloat* gu [[buffer(0)]],                                          \
    device bfloat* r_out [[buffer(1)]],                                             \
    constant SwiGluParams& p [[buffer(2)]],                                         \
    uint t [[threadgroup_position_in_grid]],                                        \
    uint tid [[thread_index_in_threadgroup]],                                       \
    uint lane [[thread_index_in_simdgroup]],                                        \
    uint sg [[simdgroup_index_in_threadgroup]]                                      \
) {                                                                                 \
    if (t >= p.t_len) return;                                                       \
    constexpr uint BLK = INTER_DIM / 3;                                             \
    constexpr uint N_B128 = INTER_DIM / 128;                                        \
    threadgroup bfloat rot_buf[INTER_DIM];                                          \
    uint g_row = t * (INTER_DIM * 2);                                               \
    uint u_row = g_row + INTER_DIM;                                                 \
    uint o_row = t * INTER_DIM;                                                     \
    for (uint kb = sg; kb < N_B128; kb += 8) {                                      \
        uint off = kb * 128 + lane * 4;                                             \
        float g0 = float(gu[g_row+off+0]), u0 = float(gu[u_row+off+0]);             \
        float g1 = float(gu[g_row+off+1]), u1 = float(gu[u_row+off+1]);             \
        float g2 = float(gu[g_row+off+2]), u2 = float(gu[u_row+off+2]);             \
        float g3 = float(gu[g_row+off+3]), u3 = float(gu[u_row+off+3]);             \
        float v0 = (g0 / (1.0f + exp(clamp(-g0, -80.0f, 80.0f)))) * u0;             \
        float v1 = (g1 / (1.0f + exp(clamp(-g1, -80.0f, 80.0f)))) * u1;             \
        float v2 = (g2 / (1.0f + exp(clamp(-g2, -80.0f, 80.0f)))) * u2;             \
        float v3 = (g3 / (1.0f + exp(clamp(-g3, -80.0f, 80.0f)))) * u3;             \
        fwht128_simdgroup(v0, v1, v2, v3, lane);                                    \
        rot_buf[off+0] = bfloat(v0); rot_buf[off+1] = bfloat(v1);                   \
        rot_buf[off+2] = bfloat(v2); rot_buf[off+3] = bfloat(v3);                   \
    }                                                                               \
    threadgroup_barrier(mem_flags::mem_threadgroup);                                \
    if constexpr (BLK == 2048) {                                                    \
        uint half_id = lane >> 4; uint h = lane & 15;                               \
        for (uint blk = 0; blk < 3; ++blk) {                                        \
            uint base = blk * 2048;                                                 \
            for (uint j0 = sg * 2; j0 < 128; j0 += 16) {                            \
                uint j = j0 + half_id;                                              \
                float v = float(rot_buf[base + h * 128 + j]);                       \
                fwht16_sublanes(v, lane);                                           \
                rot_buf[base + h * 128 + j] = bfloat(v);                            \
            }                                                                       \
        }                                                                           \
    } else if constexpr (BLK == 4096) {                                             \
        for (uint blk = 0; blk < 3; ++blk) {                                        \
            uint base = blk * 4096;                                                 \
            for (uint j = sg; j < 128; j += 8) {                                    \
                float v = float(rot_buf[base + lane * 128 + j]);                    \
                fwht32_lanes(v, lane);                                              \
                rot_buf[base + lane * 128 + j] = bfloat(v);                         \
            }                                                                       \
        }                                                                           \
    }                                                                               \
    threadgroup_barrier(mem_flags::mem_threadgroup);                                \
    for (uint i = tid; i < BLK; i += 256) {                                         \
        float x0 = float(rot_buf[0*BLK+i]), x1 = float(rot_buf[1*BLK+i]), x2 = float(rot_buf[2*BLK+i]); \
        dht3_inplace(x0, x1, x2);                                                   \
        r_out[o_row+0*BLK+i] = bfloat(x0); r_out[o_row+1*BLK+i] = bfloat(x1); r_out[o_row+2*BLK+i] = bfloat(x2); \
    }                                                                               \
}

DEFINE_SWIGLU_3X(6144)
DEFINE_SWIGLU_3X(12288)

// ---------------------------------------------------------------------------
// Generic Non-Rotated RMSNorm, Final Add+RMSNorm, SwiGLU, Gather, Unpack
// ---------------------------------------------------------------------------

kernel void add_rmsnorm_generic_bf16(
    device const bfloat* x [[buffer(0)]],
    device const bfloat* res [[buffer(1)]],
    device const bfloat* weight [[buffer(2)]],
    device bfloat* h_out [[buffer(3)]],
    device bfloat* norm_out [[buffer(4)]],
    constant NormParams& p [[buffer(5)]],
    uint t [[threadgroup_position_in_grid]],
    uint tid [[thread_index_in_threadgroup]],
    uint lane [[thread_index_in_simdgroup]],
    uint sg [[simdgroup_index_in_threadgroup]]
) {
    if (t >= p.t_len) return;
    threadgroup float sg_buf[8];
    uint row_base = t * p.d_model;
    float local_sq = 0.0f;
    for (uint i = tid; i < p.d_model; i += 256) {
        float v = float(x[row_base + i]) + (p.has_res ? float(res[row_base + i]) : 0.0f);
        if (p.has_res) {
            h_out[row_base + i] = bfloat(v);
        }
        local_sq += v * v;
    }
    float sg_val = simd_sum(local_sq);
    if (lane == 0) sg_buf[sg] = sg_val;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    float total_sq = simd_sum((lane < 8) ? sg_buf[lane] : 0.0f);
    float inv_rms = rsqrt(total_sq / float(p.d_model) + p.eps);
    for (uint i = tid; i < p.d_model; i += 256) {
        float v = p.has_res ? float(h_out[row_base + i]) : float(x[row_base + i]);
        norm_out[row_base + i] = bfloat(v * inv_rms * float(weight[i]));
    }
}

kernel void add_rmsnorm_final_bf16(
    device const bfloat* x [[buffer(0)]],
    device const bfloat* res [[buffer(1)]],
    device const bfloat* weight [[buffer(2)]],
    device bfloat* norm_out [[buffer(3)]],
    constant NormParams& p [[buffer(4)]],
    uint t [[threadgroup_position_in_grid]],
    uint tid [[thread_index_in_threadgroup]],
    uint lane [[thread_index_in_simdgroup]],
    uint sg [[simdgroup_index_in_threadgroup]]
) {
    if (t >= p.t_len) return;
    threadgroup float sg_buf[8];
    uint row_base = t * p.d_model;
    float local_sq = 0.0f;
    for (uint i = tid; i < p.d_model; i += 256) {
        float v = float(x[row_base + i]) + float(res[row_base + i]);
        local_sq += v * v;
    }
    float sg_val = simd_sum(local_sq);
    if (lane == 0) sg_buf[sg] = sg_val;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    float total_sq = simd_sum((lane < 8) ? sg_buf[lane] : 0.0f);
    float inv_rms = rsqrt(total_sq / float(p.d_model) + p.eps);
    for (uint i = tid; i < p.d_model; i += 256) {
        float v = float(x[row_base + i]) + float(res[row_base + i]);
        norm_out[row_base + i] = bfloat(v * inv_rms * float(weight[i]));
    }
}

kernel void swiglu_generic_bf16(
    device const bfloat* gu [[buffer(0)]],
    device bfloat* out [[buffer(1)]],
    constant SwiGluParams& p [[buffer(2)]],
    uint2 gid [[thread_position_in_grid]]
) {
    uint col = gid.x;
    uint row = gid.y;
    if (row >= p.t_len || col >= p.inter_dim) return;
    uint g_base = row * (p.inter_dim * 2);
    float g = float(gu[g_base + col]);
    float u = float(gu[g_base + p.inter_dim + col]);
    float silu = g / (1.0f + exp(clamp(-g, -80.0f, 80.0f)));
    out[row * p.inter_dim + col] = bfloat(silu * u);
}

kernel void unpack_sdpa_vec4(
    device const bfloat* ob [[buffer(0)]],
    device const int32_t* map_bl [[buffer(1)]],
    device bfloat* out [[buffer(2)]],
    constant UnpackRotParams& p [[buffer(3)]],
    uint2 gid [[thread_position_in_grid]]
) {
    uint d4 = gid.x;
    uint t = gid.y;
    uint total_d = p.h_q * p.head_dim;
    uint d_flat = d4 * 4;
    if (t >= p.t_b || d_flat >= total_d) return;
    uint h = d_flat / p.head_dim;
    uint d = d_flat - h * p.head_dim;
    uint bl = uint(map_bl[t]);
    uint b = bl / p.seq_l;
    uint l = bl - b * p.seq_l;
    uint in_base = ((b * p.h_q + h) * p.seq_l + l) * p.head_dim + d;
    device bfloat4* o4 = reinterpret_cast<device bfloat4*>(out);
    o4[(p.out_tok_offset + t) * (total_d / 4) + d4] =
        bfloat4(ob[in_base+0], ob[in_base+1], ob[in_base+2], ob[in_base+3]);
}

kernel void gather_rows_bf16(
    device const bfloat* src [[buffer(0)]],
    device const int32_t* indices [[buffer(1)]],
    device bfloat* dst [[buffer(2)]],
    constant GatherParams& p [[buffer(3)]],
    uint2 gid [[thread_position_in_grid]]
) {
    uint col = gid.x;
    uint row = gid.y;
    if (row >= p.n_rows || col >= p.cols) return;
    uint src_row = uint(indices[row]);
    dst[row * p.cols + col] = src[src_row * p.cols + col];
}

kernel void gather_rows_i8_sx(
    device const int8_t* src_q [[buffer(0)]],
    device const float* src_sx [[buffer(1)]],
    device const int32_t* indices [[buffer(2)]],
    device int8_t* dst_q [[buffer(3)]],
    device float* dst_sx [[buffer(4)]],
    constant GatherParams& p [[buffer(5)]],
    uint2 gid [[thread_position_in_grid]]
) {
    uint col = gid.x;
    uint row = gid.y;
    if (row >= p.n_rows || col >= p.cols) return;
    uint src_row = uint(indices[row]);
    dst_q[row * p.cols + col] = src_q[src_row * p.cols + col];
    if (col == 0) {
        dst_sx[row] = src_sx[src_row];
    }
}

// ---------------------------------------------------------------------------
// Fused Q / KV QK-Norm + RoPE-LUT + Two-Level Prefix Pack (static_kv + q_tail_kv)
// ---------------------------------------------------------------------------

kernel void q_norm_rope_pack(
    device const bfloat* qkv [[buffer(0)]],
    device const bfloat* q_norm_w [[buffer(1)]],
    device const int32_t* g_idx [[buffer(2)]],
    device const int32_t* pos [[buffer(3)]],
    device const float* cos_tab [[buffer(4)]],
    device const float* sin_tab [[buffer(5)]],
    device bfloat* q_out [[buffer(6)]],
    constant QPackParams& p [[buffer(7)]],
    uint3 tgid [[threadgroup_position_in_grid]],
    uint lane [[thread_index_in_simdgroup]],
    uint sg [[simdgroup_index_in_threadgroup]]
) {
    uint h = tgid.x * p.sg_per_tg + sg;
    uint l = tgid.y;
    uint b = tgid.z;
    if (b >= p.bsz || l >= p.seq_l || h >= p.h_q) return;

    uint half_d = p.head_dim >> 1;
    uint pairs_per_lane = half_d >> 5; // head_dim / 64 (1 for 64, 2 for 128, 4 for 256)
    int tok = g_idx[b * p.seq_l + l];
    uint out_base = ((b * p.h_q + h) * p.seq_l + l) * p.head_dim;

    if (tok < 0) {
        for (uint pi = 0; pi < pairs_per_lane; ++pi) {
            uint i = lane + pi * 32;
            q_out[out_base + i] = bfloat(0.0f);
            q_out[out_base + i + half_d] = bfloat(0.0f);
        }
        return;
    }

    uint t = uint(tok);
    uint in_base = t * p.in_stride + h * p.head_dim;
    float x1[4];
    float x2[4];
    float sq = 0.0f;
    for (uint pi = 0; pi < pairs_per_lane; ++pi) {
        uint i = lane + pi * 32;
        float a = float(qkv[in_base + i]);
        float c_v = float(qkv[in_base + i + half_d]);
        x1[pi] = a;
        x2[pi] = c_v;
        sq += a * a + c_v * c_v;
    }
    if (p.has_norm != 0) {
        float total_sq = simd_sum(sq);
        float inv_rms = rsqrt(total_sq / float(p.head_dim) + p.eps);
        for (uint pi = 0; pi < pairs_per_lane; ++pi) {
            uint i = lane + pi * 32;
            x1[pi] = x1[pi] * inv_rms * float(q_norm_w[i]);
            x2[pi] = x2[pi] * inv_rms * float(q_norm_w[i + half_d]);
        }
    }
    uint pos_off = uint(pos[t]) * half_d;
    for (uint pi = 0; pi < pairs_per_lane; ++pi) {
        uint i = lane + pi * 32;
        float c = cos_tab[pos_off + i];
        float s = sin_tab[pos_off + i];
        q_out[out_base + i] = bfloat(x1[pi] * c - x2[pi] * s);
        q_out[out_base + i + half_d] = bfloat(x2[pi] * c + x1[pi] * s);
    }
}

kernel void kv_norm_rope_pack_2level(
    device const bfloat* qkv [[buffer(0)]],
    device const bfloat* k_norm_w [[buffer(1)]],
    device const bfloat* k_static [[buffer(2)]],
    device const bfloat* v_static [[buffer(3)]],
    device const bfloat* k_qtail [[buffer(4)]],
    device const bfloat* v_qtail [[buffer(5)]],
    device const int32_t* g_idx [[buffer(6)]],
    device const int32_t* pos [[buffer(7)]],
    device const float* cos_tab [[buffer(8)]],
    device const float* sin_tab [[buffer(9)]],
    device bfloat* k_out [[buffer(10)]],
    device bfloat* v_out [[buffer(11)]],
    device bfloat* k_delta_out [[buffer(12)]],
    device bfloat* v_delta_out [[buffer(13)]],
    constant KvPack2Params& p [[buffer(14)]],
    uint3 tgid [[threadgroup_position_in_grid]],
    uint lane [[thread_index_in_simdgroup]],
    uint sg [[simdgroup_index_in_threadgroup]]
) {
    uint h = tgid.x * p.sg_per_tg + sg;
    uint pl = tgid.y;
    uint b = tgid.z;
    uint p_total = p.p_static + p.p_qtail;
    uint total_pl = p_total + p.seq_l;
    if (b >= p.bsz || pl >= total_pl || h >= p.h_kv) return;

    uint half_d = p.head_dim >> 1;
    uint pairs_per_lane = half_d >> 5;
    uint out_base = ((b * p.h_kv + h) * total_pl + pl) * p.head_dim;

    if (pl < p.p_static) {
        uint pref_base = (h * p.p_static + pl) * p.head_dim;
        for (uint pi = 0; pi < pairs_per_lane; ++pi) {
            uint i = lane + pi * 32;
            k_out[out_base + i] = k_static[pref_base + i];
            k_out[out_base + i + half_d] = k_static[pref_base + i + half_d];
            v_out[out_base + i] = v_static[pref_base + i];
            v_out[out_base + i + half_d] = v_static[pref_base + i + half_d];
        }
        return;
    }

    if (pl < p_total) {
        uint ql = pl - p.p_static;
        uint q_base = (h * p.p_qtail + ql) * p.head_dim;
        for (uint pi = 0; pi < pairs_per_lane; ++pi) {
            uint i = lane + pi * 32;
            k_out[out_base + i] = k_qtail[q_base + i];
            k_out[out_base + i + half_d] = k_qtail[q_base + i + half_d];
            v_out[out_base + i] = v_qtail[q_base + i];
            v_out[out_base + i + half_d] = v_qtail[q_base + i + half_d];
        }
        return;
    }

    uint l = pl - p_total;
    int tok = g_idx[b * p.seq_l + l];
    if (tok < 0) {
        for (uint pi = 0; pi < pairs_per_lane; ++pi) {
            uint i = lane + pi * 32;
            k_out[out_base + i] = bfloat(0.0f);
            k_out[out_base + i + half_d] = bfloat(0.0f);
            v_out[out_base + i] = bfloat(0.0f);
            v_out[out_base + i + half_d] = bfloat(0.0f);
        }
        return;
    }

    uint t = uint(tok);
    uint k_base = t * p.in_stride + p.k_off + h * p.head_dim;
    uint v_base = t * p.in_stride + p.v_off + h * p.head_dim;
    float kx1[4];
    float kx2[4];
    float sq = 0.0f;
    for (uint pi = 0; pi < pairs_per_lane; ++pi) {
        uint i = lane + pi * 32;
        float a = float(qkv[k_base + i]);
        float c_v = float(qkv[k_base + i + half_d]);
        kx1[pi] = a;
        kx2[pi] = c_v;
        sq += a * a + c_v * c_v;
    }
    if (p.has_norm != 0) {
        float total_sq = simd_sum(sq);
        float inv_rms = rsqrt(total_sq / float(p.head_dim) + p.eps);
        for (uint pi = 0; pi < pairs_per_lane; ++pi) {
            uint i = lane + pi * 32;
            kx1[pi] = kx1[pi] * inv_rms * float(k_norm_w[i]);
            kx2[pi] = kx2[pi] * inv_rms * float(k_norm_w[i + half_d]);
        }
    }
    uint pos_off = uint(pos[t]) * half_d;
    uint delta_base = (h * p.seq_l + l) * p.head_dim;
    for (uint pi = 0; pi < pairs_per_lane; ++pi) {
        uint i = lane + pi * 32;
        float c = cos_tab[pos_off + i];
        float s = sin_tab[pos_off + i];
        bfloat kr1 = bfloat(kx1[pi] * c - kx2[pi] * s);
        bfloat kr2 = bfloat(kx2[pi] * c + kx1[pi] * s);
        bfloat vr1 = qkv[v_base + i];
        bfloat vr2 = qkv[v_base + i + half_d];
        k_out[out_base + i] = kr1;
        k_out[out_base + i + half_d] = kr2;
        v_out[out_base + i] = vr1;
        v_out[out_base + i + half_d] = vr2;
        if (p.write_delta != 0 && b == 0) {
            k_delta_out[delta_base + i] = kr1;
            k_delta_out[delta_base + i + half_d] = kr2;
            v_delta_out[delta_base + i] = vr1;
            v_delta_out[delta_base + i + half_d] = vr2;
        }
    }
}

// ---------------------------------------------------------------------------
// Batched Heterogeneous-Length INT8 Group-Quantized Doc-KV Dequant + Pack
// Packs per-doc: [0..p_static) static_kv | [p_static..p_static+doc_len[b])
// on-the-fly INT8->BF16 dequantized doc KV | [p_total..p_total+seq_l) RoPE'd
// query_suffix K/V into [B, H_kv, max_l_k, head_dim] BF16 for ONE GPU pass.
// ---------------------------------------------------------------------------

kernel void kv_dequant_i8_pack_varlen_doc(
    device const bfloat* qkv [[buffer(0)]],
    device const bfloat* k_norm_w [[buffer(1)]],
    device const bfloat* k_static [[buffer(2)]],
    device const bfloat* v_static [[buffer(3)]],
    device const int8_t* k_doc_q [[buffer(4)]],
    device const float* k_doc_s [[buffer(5)]],
    device const int8_t* v_doc_q [[buffer(6)]],
    device const float* v_doc_s [[buffer(7)]],
    device const int32_t* doc_lens [[buffer(8)]],
    device const uint32_t* doc_q_offs [[buffer(9)]],
    device const uint32_t* doc_s_offs [[buffer(10)]],
    device const int32_t* pos [[buffer(11)]],
    device const float* cos_tab [[buffer(12)]],
    device const float* sin_tab [[buffer(13)]],
    device bfloat* k_out [[buffer(14)]],
    device bfloat* v_out [[buffer(15)]],
    constant KvDequantVarlenDocParams& p [[buffer(16)]],
    uint3 tgid [[threadgroup_position_in_grid]],
    uint lane [[thread_index_in_simdgroup]],
    uint sg [[simdgroup_index_in_threadgroup]]
) {
    uint h = tgid.x * p.sg_per_tg + sg;
    uint pl = tgid.y;
    uint b = tgid.z;
    if (b >= p.bsz || pl >= p.max_l_k || h >= p.h_kv) return;

    uint d_len = uint(doc_lens[b]);
    uint p_total = p.p_static + d_len;
    uint total_valid = p_total + p.seq_l;
    if (pl >= total_valid) return;

    uint half_d = p.head_dim >> 1;
    uint pairs_per_lane = half_d >> 5;
    uint out_base = ((b * p.h_kv + h) * p.max_l_k + pl) * p.head_dim;

    if (pl < p.p_static) {
        uint pref_base = (h * p.p_static + pl) * p.head_dim;
        for (uint pi = 0; pi < pairs_per_lane; ++pi) {
            uint i = lane + pi * 32;
            k_out[out_base + i] = k_static[pref_base + i];
            k_out[out_base + i + half_d] = k_static[pref_base + i + half_d];
            v_out[out_base + i] = v_static[pref_base + i];
            v_out[out_base + i + half_d] = v_static[pref_base + i + half_d];
        }
        return;
    }

    if (pl < p_total) {
        uint dl = pl - p.p_static;
        uint q_off = doc_q_offs[b];
        uint s_off = doc_s_offs[b];
        uint elem_base = (h * d_len + dl) * p.head_dim;
        for (uint pi = 0; pi < pairs_per_lane; ++pi) {
            uint i1 = lane + pi * 32;
            uint i2 = i1 + half_d;
            uint e1 = elem_base + i1;
            uint e2 = elem_base + i2;
            uint g1 = e1 / p.group_size;
            uint g2 = e2 / p.group_size;
            k_out[out_base + i1] = bfloat(float(k_doc_q[q_off + e1]) * k_doc_s[s_off + g1]);
            k_out[out_base + i2] = bfloat(float(k_doc_q[q_off + e2]) * k_doc_s[s_off + g2]);
            v_out[out_base + i1] = bfloat(float(v_doc_q[q_off + e1]) * v_doc_s[s_off + g1]);
            v_out[out_base + i2] = bfloat(float(v_doc_q[q_off + e2]) * v_doc_s[s_off + g2]);
        }
        return;
    }

    uint l = pl - p_total;
    uint t = b * p.seq_l + l;
    uint k_base = t * p.in_stride + p.k_off + h * p.head_dim;
    uint v_base = t * p.in_stride + p.v_off + h * p.head_dim;
    float kx1[4];
    float kx2[4];
    float sq = 0.0f;
    for (uint pi = 0; pi < pairs_per_lane; ++pi) {
        uint i = lane + pi * 32;
        float a = float(qkv[k_base + i]);
        float c_v = float(qkv[k_base + i + half_d]);
        kx1[pi] = a;
        kx2[pi] = c_v;
        sq += a * a + c_v * c_v;
    }
    if (p.has_norm != 0) {
        float total_sq = simd_sum(sq);
        float inv_rms = rsqrt(total_sq / float(p.head_dim) + p.eps);
        for (uint pi = 0; pi < pairs_per_lane; ++pi) {
            uint i = lane + pi * 32;
            kx1[pi] = kx1[pi] * inv_rms * float(k_norm_w[i]);
            kx2[pi] = kx2[pi] * inv_rms * float(k_norm_w[i + half_d]);
        }
    }
    uint pos_off = uint(pos[t]) * half_d;
    for (uint pi = 0; pi < pairs_per_lane; ++pi) {
        uint i = lane + pi * 32;
        float c = cos_tab[pos_off + i];
        float s = sin_tab[pos_off + i];
        k_out[out_base + i] = bfloat(kx1[pi] * c - kx2[pi] * s);
        k_out[out_base + i + half_d] = bfloat(kx2[pi] * c + kx1[pi] * s);
        v_out[out_base + i] = qkv[v_base + i];
        v_out[out_base + i + half_d] = qkv[v_base + i + half_d];
    }
}

// ---------------------------------------------------------------------------
// Causal GQA with FP32 online softmax. last_k is the inclusive final key
// already used in the last layer. Only valid query rows are unpacked.
// Only whole tiles may exit early. Even inactive SIMD groups in a partial
// tile must load shared keys and values and reach both barriers.
constant uint use_attention_row_bounds [[function_constant(0)]];
// ---------------------------------------------------------------------------

kernel void flash_attn_causal_d128(
    device const bfloat* Q [[buffer(0)]],
    device const bfloat* K [[buffer(1)]],
    device const bfloat* V [[buffer(2)]],
    device bfloat* O [[buffer(3)]],
    device const int* last_k [[buffer(4)]],
    constant FlashAttnParams& p [[buffer(5)]],
    uint3 tgid [[threadgroup_position_in_grid]],
    uint lane [[thread_index_in_simdgroup]],
    uint sg [[simdgroup_index_in_threadgroup]]
) {
    uint q_base = tgid.x * 8;
    uint q_idx = q_base + sg;
    uint h_q = tgid.y;
    uint b = tgid.z;
    if (b >= p.bsz || h_q >= p.h_q || q_base >= p.l_q) return;
    uint rows = p.l_q;
    if (use_attention_row_bounds != 0) {
        rows = min(rows, uint(max(0, last_k[b] + 1 - int(p.prefix_len))));
        if (q_base >= rows) return;
    }

    uint gqa_ratio = p.h_q / p.h_kv;
    uint h_kv = h_q / gqa_ratio;

    threadgroup bfloat k_tile[32][128];
    threadgroup bfloat v_tile[32][128];

    float q_r[4] = {0.0f, 0.0f, 0.0f, 0.0f};
    if (q_idx < rows) {
        uint q_off = (((b * p.h_q + h_q) * p.l_q + q_idx) * 128) + lane * 4;
        q_r[0] = float(Q[q_off + 0]);
        q_r[1] = float(Q[q_off + 1]);
        q_r[2] = float(Q[q_off + 2]);
        q_r[3] = float(Q[q_off + 3]);
    }

    uint last_q_in_tg = min(q_base + 7, rows - 1);
    uint max_k_tg = min(p.l_k, p.prefix_len + last_q_in_tg + 1);

    float m = -1e30f;
    float l = 0.0f;
    float o_r[4] = {0.0f, 0.0f, 0.0f, 0.0f};

    for (uint k_base = 0; k_base < max_k_tg; k_base += 32) {
        for (uint r = sg; r < 32; r += 8) {
            uint k_pos = k_base + r;
            if (k_pos < p.l_k) {
                uint kv_off = (((b * p.h_kv + h_kv) * p.l_k + k_pos) * 128) + lane * 4;
                k_tile[r][lane * 4 + 0] = K[kv_off + 0];
                k_tile[r][lane * 4 + 1] = K[kv_off + 1];
                k_tile[r][lane * 4 + 2] = K[kv_off + 2];
                k_tile[r][lane * 4 + 3] = K[kv_off + 3];
                v_tile[r][lane * 4 + 0] = V[kv_off + 0];
                v_tile[r][lane * 4 + 1] = V[kv_off + 1];
                v_tile[r][lane * 4 + 2] = V[kv_off + 2];
                v_tile[r][lane * 4 + 3] = V[kv_off + 3];
            }
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);

        if (q_idx < rows) {
            uint q_max_k = min(p.l_k, p.prefix_len + q_idx + 1);
            if (q_max_k > k_base) {
                uint k_limit = min(32u, q_max_k - k_base);
                for (uint j = 0; j < k_limit; ++j) {
                    float dot = q_r[0] * float(k_tile[j][lane * 4 + 0])
                              + q_r[1] * float(k_tile[j][lane * 4 + 1])
                              + q_r[2] * float(k_tile[j][lane * 4 + 2])
                              + q_r[3] * float(k_tile[j][lane * 4 + 3]);
                    float score = simd_sum(dot) * p.scale;
                    float m_new = max(m, score);
                    float alpha = (l == 0.0f) ? 0.0f : exp(m - m_new);
                    float pv = exp(score - m_new);
                    l = l * alpha + pv;
                    o_r[0] = o_r[0] * alpha + pv * float(v_tile[j][lane * 4 + 0]);
                    o_r[1] = o_r[1] * alpha + pv * float(v_tile[j][lane * 4 + 1]);
                    o_r[2] = o_r[2] * alpha + pv * float(v_tile[j][lane * 4 + 2]);
                    o_r[3] = o_r[3] * alpha + pv * float(v_tile[j][lane * 4 + 3]);
                    m = m_new;
                }
            }
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);
    }

    if (q_idx < rows) {
        float inv_l = (l > 0.0f) ? (1.0f / l) : 0.0f;
        uint o_off = (((b * p.h_q + h_q) * p.l_q + q_idx) * 128) + lane * 4;
        O[o_off + 0] = bfloat(o_r[0] * inv_l);
        O[o_off + 1] = bfloat(o_r[1] * inv_l);
        O[o_off + 2] = bfloat(o_r[2] * inv_l);
        O[o_off + 3] = bfloat(o_r[3] * inv_l);
    }
}

kernel void flash_attn_causal_generic(
    device const bfloat* Q [[buffer(0)]],
    device const bfloat* K [[buffer(1)]],
    device const bfloat* V [[buffer(2)]],
    device bfloat* O [[buffer(3)]],
    constant FlashAttnParams& p [[buffer(4)]],
    uint3 tgid [[threadgroup_position_in_grid]],
    uint lane [[thread_index_in_simdgroup]],
    uint sg [[simdgroup_index_in_threadgroup]]
) {
    uint q_base = tgid.x * 8;
    uint q_idx = q_base + sg;
    uint h_q = tgid.y;
    uint b = tgid.z;
    if (b >= p.bsz || h_q >= p.h_q || q_base >= p.l_q) return;

    uint gqa_ratio = p.h_q / p.h_kv;
    uint h_kv = h_q / gqa_ratio;
    uint elems_per_lane = p.head_dim >> 5; // 2 for 64, 4 for 128, 8 for 256

    float q_r[8];
    float o_r[8];
    for (uint e = 0; e < elems_per_lane; ++e) {
        o_r[e] = 0.0f;
        if (q_idx < p.l_q) {
            uint d = lane * elems_per_lane + e;
            q_r[e] = float(Q[(((b * p.h_q + h_q) * p.l_q + q_idx) * p.head_dim) + d]);
        } else {
            q_r[e] = 0.0f;
        }
    }

    if (q_idx >= p.l_q) return;
    uint q_max_k = min(p.l_k, p.prefix_len + q_idx + 1);
    float m = -1e30f;
    float l = 0.0f;

    for (uint k_pos = 0; k_pos < q_max_k; ++k_pos) {
        uint kv_base = ((b * p.h_kv + h_kv) * p.l_k + k_pos) * p.head_dim;
        float dot = 0.0f;
        for (uint e = 0; e < elems_per_lane; ++e) {
            uint d = lane * elems_per_lane + e;
            dot += q_r[e] * float(K[kv_base + d]);
        }
        float score = simd_sum(dot) * p.scale;
        float m_new = max(m, score);
        float alpha = (l == 0.0f) ? 0.0f : exp(m - m_new);
        float pv = exp(score - m_new);
        l = l * alpha + pv;
        for (uint e = 0; e < elems_per_lane; ++e) {
            uint d = lane * elems_per_lane + e;
            o_r[e] = o_r[e] * alpha + pv * float(V[kv_base + d]);
        }
        m = m_new;
    }

    float inv_l = (l > 0.0f) ? (1.0f / l) : 0.0f;
    uint o_base = ((b * p.h_q + h_q) * p.l_q + q_idx) * p.head_dim;
    for (uint e = 0; e < elems_per_lane; ++e) {
        uint d = lane * elems_per_lane + e;
        O[o_base + d] = bfloat(o_r[e] * inv_l);
    }
}

// ---------------------------------------------------------------------------
// Per-Batch Variable-Prefix Causal GQA FlashAttention (for batched Doc-KV)
// Each batch item `b` attends causally over `0 .. prefix_lens[b] + q_idx + 1`.
// ---------------------------------------------------------------------------

kernel void flash_attn_causal_varlen_d128(
    device const bfloat* Q [[buffer(0)]],
    device const bfloat* K [[buffer(1)]],
    device const bfloat* V [[buffer(2)]],
    device bfloat* O [[buffer(3)]],
    device const int32_t* prefix_lens [[buffer(4)]],
    constant FlashAttnParams& p [[buffer(5)]],
    uint3 tgid [[threadgroup_position_in_grid]],
    uint lane [[thread_index_in_simdgroup]],
    uint sg [[simdgroup_index_in_threadgroup]]
) {
    uint q_base = tgid.x * 8;
    uint q_idx = q_base + sg;
    uint h_q = tgid.y;
    uint b = tgid.z;
    if (b >= p.bsz || h_q >= p.h_q || q_base >= p.l_q) return;

    uint gqa_ratio = p.h_q / p.h_kv;
    uint h_kv = h_q / gqa_ratio;
    uint pref = uint(prefix_lens[b]);

    threadgroup bfloat k_tile[32][128];
    threadgroup bfloat v_tile[32][128];

    float q_r[4] = {0.0f, 0.0f, 0.0f, 0.0f};
    if (q_idx < p.l_q) {
        uint q_off = (((b * p.h_q + h_q) * p.l_q + q_idx) * 128) + lane * 4;
        q_r[0] = float(Q[q_off + 0]);
        q_r[1] = float(Q[q_off + 1]);
        q_r[2] = float(Q[q_off + 2]);
        q_r[3] = float(Q[q_off + 3]);
    }

    uint last_q_in_tg = min(q_base + 7, p.l_q - 1);
    uint max_k_tg = min(p.l_k, pref + last_q_in_tg + 1);

    float m = -1e30f;
    float l = 0.0f;
    float o_r[4] = {0.0f, 0.0f, 0.0f, 0.0f};

    for (uint k_base = 0; k_base < max_k_tg; k_base += 32) {
        for (uint r = sg; r < 32; r += 8) {
            uint k_pos = k_base + r;
            if (k_pos < max_k_tg) {
                uint kv_off = (((b * p.h_kv + h_kv) * p.l_k + k_pos) * 128) + lane * 4;
                k_tile[r][lane * 4 + 0] = K[kv_off + 0];
                k_tile[r][lane * 4 + 1] = K[kv_off + 1];
                k_tile[r][lane * 4 + 2] = K[kv_off + 2];
                k_tile[r][lane * 4 + 3] = K[kv_off + 3];
                v_tile[r][lane * 4 + 0] = V[kv_off + 0];
                v_tile[r][lane * 4 + 1] = V[kv_off + 1];
                v_tile[r][lane * 4 + 2] = V[kv_off + 2];
                v_tile[r][lane * 4 + 3] = V[kv_off + 3];
            }
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);

        if (q_idx < p.l_q) {
            uint q_max_k = min(p.l_k, pref + q_idx + 1);
            if (q_max_k > k_base) {
                uint k_limit = min(32u, q_max_k - k_base);
                for (uint j = 0; j < k_limit; ++j) {
                    float dot = q_r[0] * float(k_tile[j][lane * 4 + 0])
                              + q_r[1] * float(k_tile[j][lane * 4 + 1])
                              + q_r[2] * float(k_tile[j][lane * 4 + 2])
                              + q_r[3] * float(k_tile[j][lane * 4 + 3]);
                    float score = simd_sum(dot) * p.scale;
                    float m_new = max(m, score);
                    float alpha = (l == 0.0f) ? 0.0f : exp(m - m_new);
                    float pv = exp(score - m_new);
                    l = l * alpha + pv;
                    o_r[0] = o_r[0] * alpha + pv * float(v_tile[j][lane * 4 + 0]);
                    o_r[1] = o_r[1] * alpha + pv * float(v_tile[j][lane * 4 + 1]);
                    o_r[2] = o_r[2] * alpha + pv * float(v_tile[j][lane * 4 + 2]);
                    o_r[3] = o_r[3] * alpha + pv * float(v_tile[j][lane * 4 + 3]);
                    m = m_new;
                }
            }
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);
    }

    if (q_idx < p.l_q) {
        float inv_l = (l > 0.0f) ? (1.0f / l) : 0.0f;
        uint o_off = (((b * p.h_q + h_q) * p.l_q + q_idx) * 128) + lane * 4;
        O[o_off + 0] = bfloat(o_r[0] * inv_l);
        O[o_off + 1] = bfloat(o_r[1] * inv_l);
        O[o_off + 2] = bfloat(o_r[2] * inv_l);
        O[o_off + 3] = bfloat(o_r[3] * inv_l);
    }
}

kernel void flash_attn_causal_varlen_generic(
    device const bfloat* Q [[buffer(0)]],
    device const bfloat* K [[buffer(1)]],
    device const bfloat* V [[buffer(2)]],
    device bfloat* O [[buffer(3)]],
    device const int32_t* prefix_lens [[buffer(4)]],
    constant FlashAttnParams& p [[buffer(5)]],
    uint3 tgid [[threadgroup_position_in_grid]],
    uint lane [[thread_index_in_simdgroup]],
    uint sg [[simdgroup_index_in_threadgroup]]
) {
    uint q_base = tgid.x * 8;
    uint q_idx = q_base + sg;
    uint h_q = tgid.y;
    uint b = tgid.z;
    if (b >= p.bsz || h_q >= p.h_q || q_base >= p.l_q) return;

    uint gqa_ratio = p.h_q / p.h_kv;
    uint h_kv = h_q / gqa_ratio;
    uint elems_per_lane = p.head_dim >> 5;
    uint pref = uint(prefix_lens[b]);

    float q_r[8];
    float o_r[8];
    for (uint e = 0; e < elems_per_lane; ++e) {
        o_r[e] = 0.0f;
        if (q_idx < p.l_q) {
            uint d = lane * elems_per_lane + e;
            q_r[e] = float(Q[(((b * p.h_q + h_q) * p.l_q + q_idx) * p.head_dim) + d]);
        } else {
            q_r[e] = 0.0f;
        }
    }

    if (q_idx >= p.l_q) return;
    uint q_max_k = min(p.l_k, pref + q_idx + 1);
    float m = -1e30f;
    float l = 0.0f;

    for (uint k_pos = 0; k_pos < q_max_k; ++k_pos) {
        uint kv_base = ((b * p.h_kv + h_kv) * p.l_k + k_pos) * p.head_dim;
        float dot = 0.0f;
        for (uint e = 0; e < elems_per_lane; ++e) {
            uint d = lane * elems_per_lane + e;
            dot += q_r[e] * float(K[kv_base + d]);
        }
        float score = simd_sum(dot) * p.scale;
        float m_new = max(m, score);
        float alpha = (l == 0.0f) ? 0.0f : exp(m - m_new);
        float pv = exp(score - m_new);
        l = l * alpha + pv;
        for (uint e = 0; e < elems_per_lane; ++e) {
            uint d = lane * elems_per_lane + e;
            o_r[e] = o_r[e] * alpha + pv * float(V[kv_base + d]);
        }
        m = m_new;
    }

    float inv_l = (l > 0.0f) ? (1.0f / l) : 0.0f;
    uint o_base = ((b * p.h_q + h_q) * p.l_q + q_idx) * p.head_dim;
    for (uint e = 0; e < elems_per_lane; ++e) {
        uint d = lane * elems_per_lane + e;
        O[o_base + d] = bfloat(o_r[e] * inv_l);
    }
}

// ---------------------------------------------------------------------------
// Final-Layer Single-Query Last-Token GQA SDPA (Split-K across 4 simdgroups)
// Directly outputs [N_total, H_q * head_dim] without extra transpose!
// ---------------------------------------------------------------------------

kernel void flash_attn_last_tok_bf16(
    device const bfloat* Q [[buffer(0)]],
    device const bfloat* K [[buffer(1)]],
    device const bfloat* V [[buffer(2)]],
    device const int32_t* max_k_per_b [[buffer(3)]],
    device bfloat* O_flat [[buffer(4)]],
    constant LastTokAttnParams& p [[buffer(5)]],
    uint2 tgid [[threadgroup_position_in_grid]],
    uint lane [[thread_index_in_simdgroup]],
    uint sg [[simdgroup_index_in_threadgroup]]
) {
    uint h_q = tgid.x;
    uint b = tgid.y;
    if (b >= p.bsz || h_q >= p.h_q) return;

    uint gqa_ratio = p.h_q / p.h_kv;
    uint h_kv = h_q / gqa_ratio;
    uint elems_per_lane = p.head_dim >> 5; // max 8 (head_dim <= 256)
    uint valid_k = min(p.l_k, uint(max_k_per_b[b]) + 1);

    float q_r[8];
    float o_r[8];
    uint q_base = (b * p.h_q + h_q) * p.head_dim;
    for (uint e = 0; e < elems_per_lane; ++e) {
        uint d = lane * elems_per_lane + e;
        q_r[e] = float(Q[q_base + d]);
        o_r[e] = 0.0f;
    }

    float m = -1e30f;
    float l = 0.0f;
    for (uint k_pos = sg; k_pos < valid_k; k_pos += 4) {
        uint kv_base = ((b * p.h_kv + h_kv) * p.l_k + k_pos) * p.head_dim;
        float dot = 0.0f;
        for (uint e = 0; e < elems_per_lane; ++e) {
            uint d = lane * elems_per_lane + e;
            dot += q_r[e] * float(K[kv_base + d]);
        }
        float score = simd_sum(dot) * p.scale;
        float m_new = max(m, score);
        float alpha = (l == 0.0f) ? 0.0f : exp(m - m_new);
        float pv = exp(score - m_new);
        l = l * alpha + pv;
        for (uint e = 0; e < elems_per_lane; ++e) {
            uint d = lane * elems_per_lane + e;
            o_r[e] = o_r[e] * alpha + pv * float(V[kv_base + d]);
        }
        m = m_new;
    }

    threadgroup float tg_m[4];
    threadgroup float tg_l[4];
    threadgroup float tg_o[4][256];

    if (lane == 0) {
        tg_m[sg] = m;
        tg_l[sg] = l;
    }
    for (uint e = 0; e < elems_per_lane; ++e) {
        uint d = lane * elems_per_lane + e;
        tg_o[sg][d] = o_r[e];
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);

    if (sg == 0) {
        float m_all = -1e30f;
        for (uint s = 0; s < 4; ++s) {
            if (tg_l[s] > 0.0f) {
                m_all = max(m_all, tg_m[s]);
            }
        }
        float l_all = 0.0f;
        float w_s[4];
        for (uint s = 0; s < 4; ++s) {
            if (tg_l[s] > 0.0f) {
                float w = exp(tg_m[s] - m_all);
                w_s[s] = w;
                l_all += tg_l[s] * w;
            } else {
                w_s[s] = 0.0f;
            }
        }
        float inv_l = (l_all > 0.0f) ? (1.0f / l_all) : 0.0f;
        uint out_base = (p.out_row_offset + b) * (p.h_q * p.head_dim) + h_q * p.head_dim;
        for (uint e = 0; e < elems_per_lane; ++e) {
            uint d = lane * elems_per_lane + e;
            float acc = tg_o[0][d] * w_s[0] + tg_o[1][d] * w_s[1]
                      + tg_o[2][d] * w_s[2] + tg_o[3][d] * w_s[3];
            O_flat[out_base + d] = bfloat(acc * inv_l);
        }
    }
}

// ---------------------------------------------------------------------------
// Universal Metal 3 simdgroup_matrix W8A16 & W8A8 GEMM Fallback (M1–M5+)
// C[M, N] = A[M, K] @ B[N, K]^T * sw[N] (* sx[M])
// ---------------------------------------------------------------------------

kernel void gemm_w8a16_fallback(
    device const bfloat* A [[buffer(0)]],
    device const int8_t* B [[buffer(1)]],
    device const float* sw [[buffer(2)]],
    device bfloat* C [[buffer(3)]],
    constant GemmParams& p [[buffer(4)]],
    uint2 tgid [[threadgroup_position_in_grid]],
    uint tid [[thread_index_in_threadgroup]],
    uint sg [[simdgroup_index_in_threadgroup]]
) {
    int M = p.M, K = p.K, N = p.N;
    int m0 = int(tgid.y) * 32;
    int n0 = int(tgid.x) * 32;

    threadgroup float As[32][32];
    threadgroup float Bs[32][32];
    threadgroup float Cs[32][32];

    uint sg_m = (sg >> 1) * 16;
    uint sg_n = (sg & 1) * 16;

    simdgroup_float8x8 acc00 = make_filled_simdgroup_matrix<float, 8, 8>(0.0f);
    simdgroup_float8x8 acc01 = make_filled_simdgroup_matrix<float, 8, 8>(0.0f);
    simdgroup_float8x8 acc10 = make_filled_simdgroup_matrix<float, 8, 8>(0.0f);
    simdgroup_float8x8 acc11 = make_filled_simdgroup_matrix<float, 8, 8>(0.0f);

    for (int k0 = 0; k0 < K; k0 += 32) {
        // 128 threads load 32x32 = 1024 elements (8 elements per thread)
        for (uint idx = tid; idx < 1024; idx += 128) {
            uint r = idx >> 5;
            uint c = idx & 31;
            int gr = m0 + int(r);
            int gk = k0 + int(c);
            As[r][c] = (gr < M && gk < K) ? float(A[gr * K + gk]) : 0.0f;

            // B is [N, K], load B[n0 + r, k0 + c] into Bs[c][r] (transposed for matmul)
            int gn = n0 + int(r);
            Bs[c][r] = (gn < N && gk < K) ? float(B[gn * K + gk]) : 0.0f;
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);

        #pragma clang loop unroll(full)
        for (uint ks = 0; ks < 32; ks += 8) {
            simdgroup_float8x8 a0, a1, b0, b1;
            simdgroup_load(a0, &As[sg_m][ks], 32);
            simdgroup_load(a1, &As[sg_m + 8][ks], 32);
            simdgroup_load(b0, &Bs[ks][sg_n], 32);
            simdgroup_load(b1, &Bs[ks][sg_n + 8], 32);
            simdgroup_multiply_accumulate(acc00, a0, b0, acc00);
            simdgroup_multiply_accumulate(acc01, a0, b1, acc01);
            simdgroup_multiply_accumulate(acc10, a1, b0, acc10);
            simdgroup_multiply_accumulate(acc11, a1, b1, acc11);
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);
    }

    simdgroup_store(acc00, &Cs[sg_m][sg_n], 32);
    simdgroup_store(acc01, &Cs[sg_m][sg_n + 8], 32);
    simdgroup_store(acc10, &Cs[sg_m + 8][sg_n], 32);
    simdgroup_store(acc11, &Cs[sg_m + 8][sg_n + 8], 32);
    threadgroup_barrier(mem_flags::mem_threadgroup);

    for (uint idx = tid; idx < 1024; idx += 128) {
        uint r = idx >> 5;
        uint c = idx & 31;
        int gr = m0 + int(r);
        int gn = n0 + int(c);
        if (gr < M && gn < N) {
            C[gr * N + gn] = bfloat(Cs[r][c] * sw[gn]);
        }
    }
}

kernel void gemm_w8a8_fallback(
    device const int8_t* A [[buffer(0)]],
    device const int8_t* B [[buffer(1)]],
    device const float* sx [[buffer(2)]],
    device const float* sw [[buffer(3)]],
    device bfloat* C [[buffer(4)]],
    constant GemmParams& p [[buffer(5)]],
    uint2 tgid [[threadgroup_position_in_grid]],
    uint tid [[thread_index_in_threadgroup]],
    uint sg [[simdgroup_index_in_threadgroup]]
) {
    int M = p.M, K = p.K, N = p.N;
    int m0 = int(tgid.y) * 32;
    int n0 = int(tgid.x) * 32;

    threadgroup float As[32][32];
    threadgroup float Bs[32][32];
    threadgroup float Cs[32][32];

    uint sg_m = (sg >> 1) * 16;
    uint sg_n = (sg & 1) * 16;

    simdgroup_float8x8 acc00 = make_filled_simdgroup_matrix<float, 8, 8>(0.0f);
    simdgroup_float8x8 acc01 = make_filled_simdgroup_matrix<float, 8, 8>(0.0f);
    simdgroup_float8x8 acc10 = make_filled_simdgroup_matrix<float, 8, 8>(0.0f);
    simdgroup_float8x8 acc11 = make_filled_simdgroup_matrix<float, 8, 8>(0.0f);

    for (int k0 = 0; k0 < K; k0 += 32) {
        for (uint idx = tid; idx < 1024; idx += 128) {
            uint r = idx >> 5;
            uint c = idx & 31;
            int gr = m0 + int(r);
            int gk = k0 + int(c);
            As[r][c] = (gr < M && gk < K) ? float(A[gr * K + gk]) : 0.0f;
            int gn = n0 + int(r);
            Bs[c][r] = (gn < N && gk < K) ? float(B[gn * K + gk]) : 0.0f;
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);

        #pragma clang loop unroll(full)
        for (uint ks = 0; ks < 32; ks += 8) {
            simdgroup_float8x8 a0, a1, b0, b1;
            simdgroup_load(a0, &As[sg_m][ks], 32);
            simdgroup_load(a1, &As[sg_m + 8][ks], 32);
            simdgroup_load(b0, &Bs[ks][sg_n], 32);
            simdgroup_load(b1, &Bs[ks][sg_n + 8], 32);
            simdgroup_multiply_accumulate(acc00, a0, b0, acc00);
            simdgroup_multiply_accumulate(acc01, a0, b1, acc01);
            simdgroup_multiply_accumulate(acc10, a1, b0, acc10);
            simdgroup_multiply_accumulate(acc11, a1, b1, acc11);
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);
    }

    simdgroup_store(acc00, &Cs[sg_m][sg_n], 32);
    simdgroup_store(acc01, &Cs[sg_m][sg_n + 8], 32);
    simdgroup_store(acc10, &Cs[sg_m + 8][sg_n], 32);
    simdgroup_store(acc11, &Cs[sg_m + 8][sg_n + 8], 32);
    threadgroup_barrier(mem_flags::mem_threadgroup);

    for (uint idx = tid; idx < 1024; idx += 128) {
        uint r = idx >> 5;
        uint c = idx & 31;
        int gr = m0 + int(r);
        int gn = n0 + int(c);
        if (gr < M && gn < N) {
            C[gr * N + gn] = bfloat(Cs[r][c] * sx[gr] * sw[gn]);
        }
    }
}

// ---------------------------------------------------------------------------
// 2-Row FP32 Binary Classifier Head + Sigmoid & Matryoshka L2 Normalization
// ---------------------------------------------------------------------------

kernel void binary_head_sigmoid_f32(
    device const bfloat* last_h [[buffer(0)]],
    device const float* cls_w [[buffer(1)]],
    device float* probs [[buffer(2)]],
    constant BinaryHeadParams& p [[buffer(3)]],
    uint row [[threadgroup_position_in_grid]],
    uint tid [[thread_index_in_threadgroup]],
    uint lane [[thread_index_in_simdgroup]],
    uint sg [[simdgroup_index_in_threadgroup]]
) {
    if (row >= p.n_rows) return;
    threadgroup float sg_pos[8];
    threadgroup float sg_neg[8];
    uint base = row * p.hidden_size;
    float s_pos = 0.0f;
    float s_neg = 0.0f;
    for (uint i = tid; i < p.hidden_size; i += 256) {
        float h = float(last_h[base + i]);
        s_pos += h * cls_w[i];
        s_neg += h * cls_w[p.hidden_size + i];
    }
    float p_sum = simd_sum(s_pos);
    float n_sum = simd_sum(s_neg);
    if (lane == 0) {
        sg_pos[sg] = p_sum;
        sg_neg[sg] = n_sum;
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sg == 0) {
        float lp = simd_sum((lane < 8) ? sg_pos[lane] : 0.0f);
        float ln = simd_sum((lane < 8) ? sg_neg[lane] : 0.0f);
        if (lane == 0) {
            float diff = clamp(lp - ln, -80.0f, 80.0f);
            probs[row] = 1.0f / (1.0f + exp(-diff));
        }
    }
}

kernel void l2_normalize_f32(
    device const bfloat* last_h [[buffer(0)]],
    device float* out_f32 [[buffer(1)]],
    constant L2NormParams& p [[buffer(2)]],
    uint row [[threadgroup_position_in_grid]],
    uint tid [[thread_index_in_threadgroup]],
    uint lane [[thread_index_in_simdgroup]],
    uint sg [[simdgroup_index_in_threadgroup]]
) {
    if (row >= p.n_rows) return;
    threadgroup float sg_sq[8];
    uint in_base = row * p.hidden_size;
    uint out_base = row * p.target_dims;
    float local_sq = 0.0f;
    for (uint i = tid; i < p.target_dims; i += 256) {
        float v = float(last_h[in_base + i]);
        local_sq += v * v;
    }
    float s = simd_sum(local_sq);
    if (lane == 0) sg_sq[sg] = s;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    float total_sq = simd_sum((lane < 8) ? sg_sq[lane] : 0.0f);
    float inv_norm = rsqrt(max(total_sq, 1e-24f));
    for (uint i = tid; i < p.target_dims; i += 256) {
        out_f32[out_base + i] = float(last_h[in_base + i]) * inv_norm;
    }
}
"#;

/// Metal 4.0 NAX MPP `matmul2d` compute shader source (probed cleanly on Apple Silicon M5+).
pub const NAX_MSL_SOURCE: &str = r#"
#include <metal_stdlib>
#include <metal_tensor>
#include <MetalPerformancePrimitives/MetalPerformancePrimitives.h>
using namespace metal;
using namespace mpp::tensor_ops;

struct GemmParams {
    int M;
    int K;
    int N;
};

#define DEFINE_NAX_W8A8_SWIZZLE(NAME, BM, BN, NSG, SWIZZLE_M)                       \
kernel void NAME(                                                                   \
    device const int8_t* A [[buffer(0)]],                                           \
    device const int8_t* B [[buffer(1)]],                                           \
    device const float* sx [[buffer(2)]],                                           \
    device const float* sw [[buffer(3)]],                                           \
    device bfloat* C [[buffer(4)]],                                                 \
    constant GemmParams& p [[buffer(5)]],                                           \
    uint2 tgid [[threadgroup_position_in_grid]],                                    \
    uint tid [[thread_index_in_threadgroup]]                                        \
) {                                                                                 \
    int M = p.M;                                                                    \
    int K = p.K;                                                                    \
    int N = p.N;                                                                    \
    int num_n = (N + BN - 1) / BN;                                                  \
    int num_m = (M + BM - 1) / BM;                                                  \
    int linear_tg = int(tgid.y) * num_n + int(tgid.x);                              \
    int tiles_per_band = SWIZZLE_M * num_n;                                         \
    int band = linear_tg / tiles_per_band;                                          \
    int first_m = band * SWIZZLE_M;                                                 \
    int group_m = min(num_m - first_m, SWIZZLE_M);                                  \
    int rem = linear_tg - band * tiles_per_band;                                    \
    int m0 = (first_m + (rem % group_m)) * BM;                                      \
    int n0 = (rem / group_m) * BN;                                                  \
                                                                                    \
    threadgroup float sx_s[BM];                                                     \
    threadgroup float sw_s[BN];                                                     \
    for (uint i = tid; i < BM; i += NSG * 32) {                                     \
        int r = m0 + int(i);                                                        \
        sx_s[i] = (r < M) ? sx[r] : 0.0f;                                           \
    }                                                                               \
    for (uint i = tid; i < BN; i += NSG * 32) {                                     \
        int c = n0 + int(i);                                                        \
        sw_s[i] = (c < N) ? sw[c] : 0.0f;                                           \
    }                                                                               \
                                                                                    \
    auto tA = tensor<device int8_t, dextents<int32_t, 2>, tensor_inline>(           \
        const_cast<device int8_t*>(A), dextents<int32_t, 2>(K, M));                 \
    auto tB = tensor<device int8_t, dextents<int32_t, 2>, tensor_inline>(           \
        const_cast<device int8_t*>(B), dextents<int32_t, 2>(K, N));                 \
                                                                                    \
    constexpr auto desc = matmul2d_descriptor(                                      \
        BM, BN, static_cast<int>(dynamic_extent), false, true, true,                \
        matmul2d_descriptor::mode::multiply);                                       \
    matmul2d<desc, execution_simdgroups<NSG>> op;                                   \
                                                                                    \
    auto mA = tA.slice(0, m0);                                                      \
    auto mB = tB.slice(0, n0);                                                      \
    auto cT = op.get_destination_cooperative_tensor<decltype(mA), decltype(mB), int32_t>(); \
    op.run(mA, mB, cT);                                                             \
                                                                                    \
    threadgroup_barrier(mem_flags::mem_threadgroup);                                \
                                                                                    \
    auto tC = tensor<device bfloat, dextents<int32_t, 2>, tensor_inline>(C, dextents<int32_t, 2>(N, M)); \
    auto mC = tC.slice(n0, m0);                                                     \
    auto cOut = op.get_destination_cooperative_tensor<decltype(mA), decltype(mB), bfloat>(); \
    _Pragma("clang loop unroll(full)")                                              \
    for (uint16_t i = 0; i < cT.get_capacity(); ++i) {                              \
        if (cT.is_valid_element(i)) {                                               \
            auto coord = cT.get_multidimensional_index(i);                          \
            cOut[i] = bfloat(float(cT[i]) * sx_s[coord[1]] * sw_s[coord[0]]);       \
        }                                                                           \
    }                                                                               \
    cOut.store(mC);                                                                 \
}

#define DEFINE_NAX_W8A8_PLAIN(NAME, BM, BN, NSG)                                    \
kernel void NAME(                                                                   \
    device const int8_t* A [[buffer(0)]],                                           \
    device const int8_t* B [[buffer(1)]],                                           \
    device const float* sx [[buffer(2)]],                                           \
    device const float* sw [[buffer(3)]],                                           \
    device bfloat* C [[buffer(4)]],                                                 \
    constant GemmParams& p [[buffer(5)]],                                           \
    uint2 tgid [[threadgroup_position_in_grid]],                                    \
    uint tid [[thread_index_in_threadgroup]]                                        \
) {                                                                                 \
    int M = p.M;                                                                    \
    int K = p.K;                                                                    \
    int N = p.N;                                                                    \
    int m0 = int(tgid.y) * BM;                                                      \
    int n0 = int(tgid.x) * BN;                                                      \
                                                                                    \
    threadgroup float sx_s[BM];                                                     \
    threadgroup float sw_s[BN];                                                     \
    for (uint i = tid; i < BM; i += NSG * 32) {                                     \
        int r = m0 + int(i);                                                        \
        sx_s[i] = (r < M) ? sx[r] : 0.0f;                                           \
    }                                                                               \
    for (uint i = tid; i < BN; i += NSG * 32) {                                     \
        int c = n0 + int(i);                                                        \
        sw_s[i] = (c < N) ? sw[c] : 0.0f;                                           \
    }                                                                               \
                                                                                    \
    auto tA = tensor<device int8_t, dextents<int32_t, 2>, tensor_inline>(           \
        const_cast<device int8_t*>(A), dextents<int32_t, 2>(K, M));                 \
    auto tB = tensor<device int8_t, dextents<int32_t, 2>, tensor_inline>(           \
        const_cast<device int8_t*>(B), dextents<int32_t, 2>(K, N));                 \
                                                                                    \
    constexpr auto desc = matmul2d_descriptor(                                      \
        BM, BN, static_cast<int>(dynamic_extent), false, true, true,                \
        matmul2d_descriptor::mode::multiply);                                       \
    matmul2d<desc, execution_simdgroups<NSG>> op;                                   \
                                                                                    \
    auto mA = tA.slice(0, m0);                                                      \
    auto mB = tB.slice(0, n0);                                                      \
    auto cT = op.get_destination_cooperative_tensor<decltype(mA), decltype(mB), int32_t>(); \
    op.run(mA, mB, cT);                                                             \
                                                                                    \
    threadgroup_barrier(mem_flags::mem_threadgroup);                                \
                                                                                    \
    auto tC = tensor<device bfloat, dextents<int32_t, 2>, tensor_inline>(C, dextents<int32_t, 2>(N, M)); \
    auto mC = tC.slice(n0, m0);                                                     \
    auto cOut = op.get_destination_cooperative_tensor<decltype(mA), decltype(mB), bfloat>(); \
    _Pragma("clang loop unroll(full)")                                              \
    for (uint16_t i = 0; i < cT.get_capacity(); ++i) {                              \
        if (cT.is_valid_element(i)) {                                               \
            auto coord = cT.get_multidimensional_index(i);                          \
            cOut[i] = bfloat(float(cT[i]) * sx_s[coord[1]] * sw_s[coord[0]]);       \
        }                                                                           \
    }                                                                               \
    cOut.store(mC);                                                                 \
}

#define DEFINE_NAX_W8A16(NAME, BM, BN, NSG)                                         \
kernel void NAME(                                                                   \
    device const bfloat* A [[buffer(0)]],                                           \
    device const int8_t* B [[buffer(1)]],                                           \
    device const float* sw [[buffer(2)]],                                           \
    device bfloat* C [[buffer(3)]],                                                 \
    constant GemmParams& p [[buffer(4)]],                                           \
    uint2 tgid [[threadgroup_position_in_grid]],                                    \
    uint tid [[thread_index_in_threadgroup]]                                        \
) {                                                                                 \
    int M = p.M;                                                                    \
    int K = p.K;                                                                    \
    int N = p.N;                                                                    \
    int m0 = int(tgid.y) * BM;                                                      \
    int n0 = int(tgid.x) * BN;                                                      \
                                                                                    \
    threadgroup float sw_s[BN];                                                     \
    for (uint i = tid; i < BN; i += NSG * 32) {                                     \
        int c = n0 + int(i);                                                        \
        sw_s[i] = (c < N) ? sw[c] : 0.0f;                                           \
    }                                                                               \
                                                                                    \
    auto tA = tensor<device bfloat, dextents<int32_t, 2>, tensor_inline>(           \
        const_cast<device bfloat*>(A), dextents<int32_t, 2>(K, M));                 \
    auto tB = tensor<device int8_t, dextents<int32_t, 2>, tensor_inline>(           \
        const_cast<device int8_t*>(B), dextents<int32_t, 2>(K, N));                 \
                                                                                    \
    constexpr auto desc = matmul2d_descriptor(                                      \
        BM, BN, static_cast<int>(dynamic_extent), false, true, false,               \
        matmul2d_descriptor::mode::multiply);                                       \
    matmul2d<desc, execution_simdgroups<NSG>> op;                                   \
                                                                                    \
    auto mA = tA.slice(0, m0);                                                      \
    auto mB = tB.slice(0, n0);                                                      \
    auto cT = op.get_destination_cooperative_tensor<decltype(mA), decltype(mB), float>(); \
    op.run(mA, mB, cT);                                                             \
                                                                                    \
    threadgroup_barrier(mem_flags::mem_threadgroup);                                \
                                                                                    \
    auto tC = tensor<device bfloat, dextents<int32_t, 2>, tensor_inline>(C, dextents<int32_t, 2>(N, M)); \
    auto mC = tC.slice(n0, m0);                                                     \
    auto cOut = op.get_destination_cooperative_tensor<decltype(mA), decltype(mB), bfloat>(); \
    _Pragma("clang loop unroll(full)")                                              \
    for (uint16_t i = 0; i < cT.get_capacity(); ++i) {                              \
        if (cT.is_valid_element(i)) {                                               \
            auto coord = cT.get_multidimensional_index(i);                          \
            cOut[i] = bfloat(cT[i] * sw_s[coord[0]]);                               \
        }                                                                           \
    }                                                                               \
    cOut.store(mC);                                                                 \
}

DEFINE_NAX_W8A8_SWIZZLE(nax_w8a8_sw8_64x128_4, 64, 128, 4, 8)
DEFINE_NAX_W8A8_PLAIN(nax_w8a8_32x128_4, 32, 128, 4)
DEFINE_NAX_W8A8_PLAIN(nax_w8a8_32x32_1, 32, 32, 1)
DEFINE_NAX_W8A16(nax_w8a16_64x128_4, 64, 128, 4)
DEFINE_NAX_W8A16(nax_w8a16_32x128_4, 32, 128, 4)
"#;
