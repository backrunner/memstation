//! Pure-Rust + `objc2-metal` local Apple Silicon GPU inference engine for MemStation
//! Reranking and Causal Embeddings, plus a `llama-server` subprocess fallback for
//! non-macOS hosts or `.gguf` models.
//!
//! Zero C++, zero MLX, zero Python.

pub mod cache;
pub mod config;
pub mod engine;
pub mod error;
pub mod kv_store;
pub mod llama;
pub mod manager;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod metal;
pub mod model_loader;
pub mod profile;
pub mod scheduler;

pub use cache::{
    ByteSized, DOC_TOKEN_LRU_MAX, QUERY_PREFIX_LRU_MAX, QUERY_PREFIX_LRU_MAX_BYTES,
    QueryPrefixKVCache, TokenIDCache, build_attn_buckets, build_dp_batches, pack_token_chunks,
    tokenizer_fingerprint,
};
pub use config::{
    BackendKind, CascadeMeta, CascadeOutput, EmbedEngineConfig, EmbedInputType, EmbedMeta,
    EmbedOutput, EmbeddingKvStats, LocalKvCacheStats, LocalRuntimeConfig, RerankEngineConfig,
    RerankMeta, RerankOutput, RerankResult, RerankerKvStats, ResolvedBackend, RuntimeHealth,
    RuntimeMode, is_apple_silicon, is_gguf_model, resolve_backend,
};
pub use engine::{EmbeddingEngine, PreparedEmbed, PreparedRerank, RerankEngine};
pub use error::{MetalError, Result};
pub use kv_store::{
    DEFAULT_DOC_KV_DISK_BYTES, DEFAULT_DOC_KV_MIN_HIDDEN_SIZE, DEFAULT_DOC_KV_MIN_TOKENS,
    DEFAULT_DOC_KV_RAM_BYTES, KV_GROUP_SIZE, KvStoreStats, PersistentDocKvStore, QuantizedDocKv,
    QuantizedLayerKv, QuantizedTensorI8, dequantize_i8_to_bf16, doc_kv_cache_key,
    quantize_bf16_to_i8,
};
pub use llama::{LlamaServerBackend, build_llama_server_args};
pub use manager::LocalRuntimeManager;
pub use model_loader::{
    ModelConfig, SafetensorsStore, discover_cached_embed_models, discover_cached_models,
    lookup_local_hf_snapshot, resolve_model_path,
};
pub use profile::{
    EmbeddingProfile, PoolingMode, RerankerProfile, detect_embedding_profile,
    detect_reranker_profile,
};
pub use scheduler::{Priority, PriorityGPUScheduler};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_loader::{
        decode_e4m3fn, decode_e8m0, dequant_affine_row, dequant_mxfp8_row, nax_rotate_row_inplace,
        supports_nax_rotation_width,
    };
    use std::sync::Arc;
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    use std::time::Instant;

    struct DummyKv(usize);
    impl ByteSized for DummyKv {
        fn byte_size(&self) -> usize {
            self.0
        }
    }

    #[test]
    fn config_validation_and_backend_resolution() {
        let mut cfg = LocalRuntimeConfig::default();
        assert!(!cfg.enabled());
        cfg.validate().unwrap();

        cfg.mode = RuntimeMode::Auto;
        cfg.model = "mlx-community/Qwen3-Reranker-0.6B-mxfp8".to_string();
        assert_eq!(
            resolve_backend(&cfg, true).unwrap().backend,
            BackendKind::Metal
        );
        assert_eq!(
            resolve_backend(&cfg, false).unwrap().backend,
            BackendKind::Llama
        );

        cfg.model = "/tmp/model.gguf".to_string();
        assert_eq!(
            resolve_backend(&cfg, true).unwrap().backend,
            BackendKind::Llama
        );
        cfg.mode = RuntimeMode::Metal;
        assert!(resolve_backend(&cfg, true).is_err());

        cfg.mode = RuntimeMode::Metal;
        cfg.model = "mlx-community/Qwen3-Reranker-0.6B-mxfp8".to_string();
        assert!(resolve_backend(&cfg, false).is_err());
    }

    #[test]
    fn profile_auto_detection() {
        assert_eq!(
            detect_reranker_profile("mlx-community/Qwen3-Reranker-0.6B-mxfp8", "qwen3", "auto")
                .unwrap()
                .name,
            "qwen3_reranker"
        );
        assert_eq!(
            detect_reranker_profile("mixedbread-ai/mxbai-rerank-large-v2", "qwen2", "auto")
                .unwrap()
                .name,
            "mxbai_rerank_v2"
        );
        assert_eq!(
            detect_reranker_profile("BAAI/bge-reranker-v2-gemma", "gemma", "auto")
                .unwrap()
                .name,
            "bge_reranker_gemma"
        );
        assert_eq!(
            detect_embedding_profile("mlx-community/Qwen3-Embedding-0.6B-mxfp8", "qwen3").name,
            "qwen3_embedding"
        );
        assert_eq!(
            detect_embedding_profile("intfloat/e5-mistral-7b-instruct", "mistral").name,
            "e5_causal"
        );
    }

    #[test]
    fn query_prefix_kv_cache_enforces_entry_and_byte_budgets() {
        let cache: QueryPrefixKVCache<DummyKv> = QueryPrefixKVCache::new(3, 2048);
        cache.put("q1".to_string(), Arc::new(DummyKv(1024)));
        cache.put("q2".to_string(), Arc::new(DummyKv(1024)));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_bytes(), 2048);

        // Touch q1 so q2 becomes LRU, then insert q3 (1024 bytes) -> evicts q2 to stay <= 2048 bytes.
        assert!(cache.get("q1").is_some());
        cache.put("q3".to_string(), Arc::new(DummyKv(1024)));
        assert!(cache.contains("q1"));
        assert!(!cache.contains("q2"));
        assert!(cache.contains("q3"));
        assert_eq!(cache.total_bytes(), 2048);
    }

    #[test]
    fn mxfp8_and_affine_dequant_accuracy() {
        // E8M0: 127 -> 2^0 = 1.0, 115 -> 2^-12
        assert!((decode_e8m0(127) - 1.0).abs() < 1e-12);
        assert!((decode_e8m0(115) - 2.0f32.powi(-12)).abs() < 1e-12);
        // E4M3FN: 0x38 = exp 7, mant 0 -> 1.0; 0xB8 -> -1.0; 0x7E = 448.0
        assert!((decode_e4m3fn(0x38) - 1.0).abs() < 1e-7);
        assert!((decode_e4m3fn(0xB8) + 1.0).abs() < 1e-7);
        assert!((decode_e4m3fn(0x7E) - 448.0).abs() < 1e-4);

        let mut out = [0.0f32; 32];
        let w = [0x38u8; 32];
        let s = [128u8; 1]; // 2^1 = 2.0
        dequant_mxfp8_row(&w, &s, 32, &mut out);
        for &v in &out {
            assert!((v - 2.0).abs() < 1e-6);
        }

        // 4-bit affine packing test: 8 nibbles [0, 1, 2, 3, 4, 5, 6, 7] -> 0x76543210
        let packed = 0x7654_3210u32.to_le_bytes();
        let mut aout = [0.0f32; 8];
        dequant_affine_row(&packed, &[0.5], Some(&[-1.0]), 4, 8, &mut aout).unwrap();
        for (i, &v) in aout.iter().enumerate() {
            let expected = (i as f32) * 0.5 - 1.0;
            assert!((v - expected).abs() < 1e-6);
        }
    }

    #[test]
    fn orthogonal_hadamard_dht_rotations_are_exact_involutions() {
        for &k in &[1024usize, 2048, 2560, 3072, 4096, 6144, 9728, 12288] {
            assert!(supports_nax_rotation_width(k));
            let orig: Vec<f32> = (0..k)
                .map(|i| (((i * 73 + 19) % 257) as f32 - 128.0) / 37.0)
                .collect();
            let mut v = orig.clone();
            nax_rotate_row_inplace(&mut v);

            // Check norm preservation: ||H v||_2 == ||v||_2
            let n0: f64 = orig.iter().map(|&x| (x as f64) * (x as f64)).sum();
            let n1: f64 = v.iter().map(|&x| (x as f64) * (x as f64)).sum();
            assert!(
                ((n1 - n0).abs() / n0) < 1e-4,
                "norm drift for K={k}: n0={n0}, n1={n1}"
            );

            // Check symmetry & involution: H (H v) == v
            nax_rotate_row_inplace(&mut v);
            let max_err = orig
                .iter()
                .zip(v.iter())
                .map(|(&a, &b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            assert!(
                max_err < 1e-3,
                "involution H(H(x)) != x for K={k}: max_err={max_err}"
            );
        }
    }

    #[test]
    fn dp_batching_and_token_chunking() {
        let seqs: Vec<(usize, Vec<u32>)> = (0..20)
            .map(|i| (i, vec![1u32; 16 + (i % 7) * 32]))
            .collect();
        let chunks = pack_token_chunks(&seqs, 512);
        let total: usize = chunks.iter().map(|c| c.len()).sum();
        assert_eq!(total, 20);

        let batches = build_dp_batches(&seqs, 8, 1024, 150);
        let b_total: usize = batches.iter().map(|b| b.len()).sum();
        assert_eq!(b_total, 20);
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn metal_context_initializes_and_fallback_gemm_matches_fp32_reference() {
        use crate::metal::device::GemmParams;
        use half::bf16;

        let ctx = crate::metal::MetalContext::new().expect("MetalContext init failed");
        println!(
            "Metal GPU: {}, NAX Metal 4 enabled: {} ({})",
            ctx.device_name(),
            ctx.supports_nax(),
            ctx.nax_probe_info()
        );
        assert!(!ctx.device_name().is_empty());

        // Verify Metal 3 universal simdgroup_matrix W8A16 & W8A8 fallback GEMMs on non-multiple-of-32 shapes!
        let (m, k, n) = (37usize, 96usize, 53usize);
        let mut a_i8 = vec![0i8; m * k];
        let mut b_i8 = vec![0i8; n * k];
        let mut seed: u64 = 0x1234_5678_9ABC_DEF1;
        let mut next_i8 = || -> i8 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (((seed >> 32) % 121) as i32 - 60) as i8
        };
        for v in &mut a_i8 {
            *v = next_i8();
        }
        for v in &mut b_i8 {
            *v = next_i8();
        }
        let sx: Vec<f32> = (0..m).map(|i| 0.005 + (i as f32) * 0.0003).collect();
        let sw: Vec<f32> = (0..n).map(|j| 0.01 + (j as f32) * 0.0004).collect();
        let a_bf: Vec<u16> = (0..m)
            .flat_map(|r| {
                let s = sx[r];
                a_i8[r * k..(r + 1) * k]
                    .iter()
                    .map(move |&v| bf16::from_f32((v as f32) * s).to_bits())
            })
            .collect();

        let buf_a8 = ctx.buffer_from_slice(&a_i8).unwrap();
        let buf_abf = ctx.buffer_from_slice(&a_bf).unwrap();
        let buf_b8 = ctx.buffer_from_slice(&b_i8).unwrap();
        let buf_sx = ctx.buffer_from_slice(&sx).unwrap();
        let buf_sw = ctx.buffer_from_slice(&sw).unwrap();
        let buf_c16 = ctx.alloc_buffer(m * n * 2).unwrap();
        let buf_c8 = ctx.alloc_buffer(m * n * 2).unwrap();

        let gp = GemmParams {
            m: m as i32,
            k: k as i32,
            n: n as i32,
        };
        let pass = ctx.begin_pass().unwrap();
        pass.dispatch_tg(
            &ctx.core.gemm_w8a16_fallback,
            &[&buf_abf, &buf_b8, &buf_sw, &buf_c16],
            Some(&gp),
            (n.div_ceil(32), m.div_ceil(32), 1),
            (128, 1, 1),
        );
        pass.dispatch_tg(
            &ctx.core.gemm_w8a8_fallback,
            &[&buf_a8, &buf_b8, &buf_sx, &buf_sw, &buf_c8],
            Some(&gp),
            (n.div_ceil(32), m.div_ceil(32), 1),
            (128, 1, 1),
        );
        pass.commit_and_wait().unwrap();

        let c16 = buf_c16.as_slice::<u16>(m * n);
        let c8 = buf_c8.as_slice::<u16>(m * n);
        let mut ref_sq = 0.0f64;
        let mut err16_sq = 0.0f64;
        let mut err8_sq = 0.0f64;
        for r in 0..m {
            for c in 0..n {
                let mut acc = 0i32;
                for kk in 0..k {
                    acc += (a_i8[r * k + kk] as i32) * (b_i8[c * k + kk] as i32);
                }
                let rv = (acc as f64) * (sx[r] as f64) * (sw[c] as f64);
                let v16 = bf16::from_bits(c16[r * n + c]).to_f32() as f64;
                let v8 = bf16::from_bits(c8[r * n + c]).to_f32() as f64;
                ref_sq += rv * rv;
                err16_sq += (v16 - rv) * (v16 - rv);
                err8_sq += (v8 - rv) * (v8 - rv);
            }
        }
        let rms = (ref_sq / ((m * n) as f64)).sqrt().max(1e-6);
        let rel16 = (err16_sq / ((m * n) as f64)).sqrt() / rms;
        let rel8 = (err8_sq / ((m * n) as f64)).sqrt() / rms;
        assert!(
            rel16 < 0.01,
            "Metal 3 W8A16 fallback rel err too high: {rel16}"
        );
        assert!(
            rel8 < 0.01,
            "Metal 3 W8A8 fallback rel err too high: {rel8}"
        );
    }

    #[tokio::test]
    async fn priority_gpu_scheduler_orders_interactive_before_prewarm_before_background() {
        let sched = PriorityGPUScheduler::new();
        let order = Arc::new(parking_lot::Mutex::new(Vec::<&'static str>::new()));

        // Block scheduler thread briefly so all 3 priorities queue up cleanly before dispatch.
        let gate_rx = sched.submit_callable(Priority::Interactive, || {
            std::thread::sleep(std::time::Duration::from_millis(25));
            Ok(())
        });

        let o_bg = order.clone();
        let rx_bg = sched.submit_callable(Priority::Background, move || {
            o_bg.lock().push("background");
            Ok(())
        });
        let o_pw = order.clone();
        let rx_pw = sched.submit_callable(Priority::Prewarm, move || {
            o_pw.lock().push("prewarm");
            Ok(())
        });
        let o_int = order.clone();
        let rx_int = sched.submit_callable(Priority::Interactive, move || {
            o_int.lock().push("interactive");
            Ok(())
        });

        gate_rx.await.unwrap().unwrap();
        rx_int.await.unwrap().unwrap();
        rx_pw.await.unwrap().unwrap();
        rx_bg.await.unwrap().unwrap();

        assert_eq!(*order.lock(), vec!["interactive", "prewarm", "background"]);
        sched.shutdown();
    }

    /// Live M5 Max end-to-end numerical parity & latency verification against cached
    /// `mlx-community/Qwen3-Reranker-0.6B-mxfp8` (and `4B-mxfp8` when cached).
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[tokio::test]
    #[ignore = "requires locally cached Qwen3-Reranker-0.6B-mxfp8 safetensors in ~/.cache/huggingface/hub"]
    async fn live_m5_max_qwen3_reranker_mxfp8_parity_and_latency() {
        let model_06b = "mlx-community/Qwen3-Reranker-0.6B-mxfp8";
        assert!(
            lookup_local_hf_snapshot(model_06b).is_some(),
            "expected {model_06b} in local HF cache"
        );

        let cfg = LocalRuntimeConfig {
            mode: RuntimeMode::Metal,
            model: model_06b.to_string(),
            alias: model_06b.to_string(),
            ..Default::default()
        };

        let mgr = LocalRuntimeManager::new(cfg);
        let t_load = Instant::now();
        let health = mgr.start().await.expect("start 0.6B-mxfp8 failed");
        let load_ms = t_load.elapsed().as_secs_f64() * 1000.0;
        println!(
            "=== 0.6B-mxfp8 loaded in {load_ms:.1} ms | device={} | kernels={:?} | profiles={:?} ===",
            health.device, health.kernels, health.profiles
        );
        assert_eq!(health.state, "ready");
        assert_eq!(health.backend, Some(BackendKind::Metal));

        let query = "What is the capital of France and what river flows through it?";
        let docs = vec![
            "Paris is the capital and largest city of France. The Seine River flows right through the heart of Paris.".to_string(),
            "Banana bread is a type of sweet bread made from mashed bananas, flour, sugar, and butter.".to_string(),
            "PostgreSQL supports vector similarity search via the pgvector extension with HNSW and IVFFlat indexes.".to_string(),
            "Located in northern central France along the Seine river, Paris has served as the French national capital for centuries.".to_string(),
            "To replace a bicycle inner tube, remove the wheel, pry one side of the tire off with tire levers, and inspect for punctures.".to_string(),
        ];

        // Cold query (prefills delta q_tail KV + scores 5 docs).
        let t_cold = Instant::now();
        let out_cold = mgr
            .rerank(Some(model_06b), query, &docs, None)
            .await
            .expect("cold rerank failed");
        let cold_ms = t_cold.elapsed().as_secs_f64() * 1000.0;

        // Warm query (hits delta QueryPrefixKVCache + TokenIDCache).
        let t_warm = Instant::now();
        let out_warm = mgr
            .rerank(Some(model_06b), query, &docs, None)
            .await
            .expect("warm rerank failed");
        let warm_ms = t_warm.elapsed().as_secs_f64() * 1000.0;

        println!(
            "0.6B-mxfp8 5 docs | cold={cold_ms:.2} ms (gpu={:.2} ms) | warm={warm_ms:.2} ms (gpu={:.2} ms) | kernel={}",
            out_cold.meta.gpu_ms, out_warm.meta.gpu_ms, out_warm.meta.kernel
        );
        let mut by_idx = vec![0.0f64; docs.len()];
        for r in &out_warm.results {
            println!(
                "  doc[{}] score={:.6} :: {}",
                r.index,
                r.relevance_score,
                &docs[r.index][..docs[r.index].len().min(60)]
            );
            by_idx[r.index] = r.relevance_score;
        }

        // Relevant docs (0 and 3) MUST score > 0.7; irrelevant docs (1, 2, 4) MUST score < 0.2!
        assert!(
            by_idx[0] > 0.7,
            "relevant doc[0] scored too low: {}",
            by_idx[0]
        );
        assert!(
            by_idx[3] > 0.7,
            "relevant doc[3] scored too low: {}",
            by_idx[3]
        );
        assert!(
            by_idx[1] < 0.2,
            "irrelevant doc[1] scored too high: {}",
            by_idx[1]
        );
        assert!(
            by_idx[2] < 0.2,
            "irrelevant doc[2] scored too high: {}",
            by_idx[2]
        );
        assert!(
            by_idx[4] < 0.2,
            "irrelevant doc[4] scored too high: {}",
            by_idx[4]
        );

        // Batch latency benchmark: 32 documents (~100 tokens each) with warm query prefix.
        let bench_docs: Vec<String> = (0..32)
            .map(|i| {
                if i == 7 {
                    "Paris is the capital of France and the Seine flows through the city past Notre-Dame and the Eiffel Tower.".to_string()
                } else {
                    format!(
                        "Passage number {i} discusses distributed consensus protocols, Raft leader election, \
                         write-ahead logging, compaction strategies, and storage durability across commodity clusters."
                    )
                }
            })
            .collect();
        // Warmup token cache once.
        let _ = mgr
            .rerank(Some(model_06b), query, &bench_docs, None)
            .await
            .unwrap();
        let t_b32 = Instant::now();
        let out_b32 = mgr
            .rerank(Some(model_06b), query, &bench_docs, None)
            .await
            .unwrap();
        let b32_ms = t_b32.elapsed().as_secs_f64() * 1000.0;
        println!(
            "0.6B-mxfp8 32 docs | total={b32_ms:.2} ms (gpu={:.2} ms, doc_tokens={}) | top1=doc[{}] ({:.5})",
            out_b32.meta.gpu_ms,
            out_b32.meta.doc_tokens,
            out_b32.results[0].index,
            out_b32.results[0].relevance_score
        );
        assert_eq!(out_b32.results[0].index, 7);
        assert!(out_b32.results[0].relevance_score > 0.7);

        // If 4B-mxfp8 is also cached locally, test co-resident two-stage cascade (0.6B -> 4B)!
        let model_4b = "mlx-community/Qwen3-Reranker-4B-mxfp8";
        if lookup_local_hf_snapshot(model_4b).is_some() {
            let t_4b = Instant::now();
            let h2 = mgr
                .ensure_rerank_models(&[model_06b.to_string(), model_4b.to_string()])
                .await
                .expect("load co-resident 4B-mxfp8 failed");
            let load_4b_ms = t_4b.elapsed().as_secs_f64() * 1000.0;
            println!(
                "=== 4B-mxfp8 co-loaded in {load_4b_ms:.1} ms | active={:?} | kernels={:?} ===",
                h2.active_models, h2.kernels
            );

            // Test speculative prewarm for 4B + two-stage cascade!
            let _ = mgr.prewarm_query_kv(query, Some(&[model_4b.to_string()]));
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;

            let t_cas = Instant::now();
            let cas = mgr
                .rerank_cascade(model_06b, Some(model_4b), query, &docs, None, 3)
                .await
                .expect("cascade failed");
            let cas_ms = t_cas.elapsed().as_secs_f64() * 1000.0;
            println!(
                "Cascade 0.6B->4B (5 docs, promote_k=3) | total={cas_ms:.2} ms | s1_ms={:.2} | s2_ms={:.2} | s2_err={:?}",
                cas.meta.stage1_ms, cas.meta.stage2_ms, cas.stage2_error
            );
            assert!(cas.stage2_error.is_none());
            assert_eq!(cas.stage2_results.len(), 3);
            for r in &cas.stage2_results {
                println!("  stage2 doc[{}] score={:.6}", r.index, r.relevance_score);
            }
            assert!(
                cas.stage2_results[0].index == 0 || cas.stage2_results[0].index == 3,
                "4B stage2 top result should be relevant doc 0 or 3, got {:?}",
                cas.stage2_results
            );
            assert!(cas.stage2_results[0].relevance_score > 0.7);
            assert!(cas.stage2_results[2].relevance_score < 0.2);
        }

        // Verify co-resident causal EmbeddingEngine (Matryoshka 512d + FP32 L2 normalization)
        // alongside the resident reranker(s) inside the same LocalRuntimeManager!
        let h_emb = mgr
            .ensure_embedding_model(model_06b, 512)
            .await
            .expect("load co-resident causal embedding engine failed");
        assert_eq!(h_emb.embed_dimensions, 512);
        let emb_out = mgr
            .embed(
                Some(model_06b),
                &[
                    "What is the capital of France?".to_string(),
                    "Paris is the capital city of France.".to_string(),
                ],
                EmbedInputType::Query,
                Some(512),
            )
            .await
            .expect("causal embed failed");
        assert_eq!(emb_out.embeddings.len(), 2);
        assert_eq!(emb_out.embeddings[0].len(), 512);
        let norm0: f32 = emb_out.embeddings[0]
            .iter()
            .map(|x| x * x)
            .sum::<f32>()
            .sqrt();
        assert!(
            (norm0 - 1.0).abs() < 1e-4,
            "embedding must be FP32 L2-normalized, got norm={norm0}"
        );
        println!(
            "Co-resident causal embed (2 texts, 512d Matryoshka, static_query_kv) | gpu={:.2} ms | norm={norm0:.6} | kernel={}",
            emb_out.meta.gpu_ms, emb_out.meta.kernel
        );

        // Verify exact mathematical parity between static_query_kv path and full unprefixed
        // prompt tokenization (passing explicit "Instruct: ..." bypasses static_query_kv).
        let explicit_full = format!(
            "{}What is the capital of France?",
            crate::profile::QWEN3_EMBEDDING_PROFILE.query_prefix
        );
        let emb_ref = mgr
            .embed(
                Some(model_06b),
                &[explicit_full],
                EmbedInputType::Query,
                Some(512),
            )
            .await
            .expect("reference full-prefix causal embed failed");
        let cos_parity: f32 = emb_out.embeddings[0]
            .iter()
            .zip(emb_ref.embeddings[0].iter())
            .map(|(a, b)| a * b)
            .sum();
        println!("Static query_prefix KV vs full prefill cosine parity = {cos_parity:.6}");
        assert!(
            cos_parity > 0.999,
            "static_query_kv must match full prefill (cosine={cos_parity})"
        );

        mgr.close();
    }

    #[test]
    fn llama_server_args_include_kv_quantization_and_ram_cache() {
        let cfg = LocalRuntimeConfig {
            mode: RuntimeMode::Llama,
            model: "/models/ranker.gguf".to_string(),
            alias: "local-ranker".to_string(),
            kv_cache_type: "q8_0".to_string(),
            cache_ram_mb: 2048,
            ..LocalRuntimeConfig::default()
        }
        .normalized();

        let args = build_llama_server_args(&cfg, "/models/ranker.gguf", 18082);
        assert!(args.windows(2).any(|w| w == ["-ctk", "q8_0"]));
        assert!(args.windows(2).any(|w| w == ["-ctv", "q8_0"]));
        assert!(args.windows(2).any(|w| w == ["--cache-ram", "2048"]));
        assert!(args.iter().any(|a| a == "-kvu"));
        assert!(args.iter().any(|a| a == "--reranking"));

        let f16_cfg = LocalRuntimeConfig {
            kv_cache_type: "f16".to_string(),
            ..cfg
        };
        let f16_args = build_llama_server_args(&f16_cfg, "/models/ranker.gguf", 18082);
        assert!(!f16_args.iter().any(|a| a == "-ctk" || a == "-ctv"));
    }

    #[test]
    fn token_id_cache_persists_and_rejects_mismatched_fingerprint() {
        let dir = std::env::temp_dir().join(format!(
            "memstation_tok_cache_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("tokens.mstk");

        let cache = TokenIDCache::new(128);
        cache.put_many(vec![
            ("alpha".to_string(), Arc::new(vec![10, 20, 30])),
            ("中文测试".to_string(), Arc::new(vec![42, 99])),
        ]);
        let saved = cache.save_to_file(&path, "fp_abc123").unwrap();
        assert_eq!(saved, 2);

        let restored = TokenIDCache::new(128);
        let loaded = restored.load_from_file(&path, "fp_abc123").unwrap();
        assert_eq!(loaded, 2);
        assert_eq!(restored.get("alpha").as_deref(), Some(&vec![10, 20, 30]));
        assert_eq!(restored.get("中文测试").as_deref(), Some(&vec![42, 99]));

        let wrong_fp = TokenIDCache::new(128);
        assert_eq!(wrong_fp.load_from_file(&path, "fp_other").unwrap(), 0);
        assert!(wrong_fp.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn doc_first_profile_never_auto_enabled_on_stock_qwen3_reranker() {
        let stock =
            detect_reranker_profile("mlx-community/Qwen3-Reranker-4B-mxfp8", "qwen3", "auto")
                .unwrap();
        assert!(!stock.doc_first);
        assert_eq!(stock.name, "qwen3_reranker");

        let explicit = detect_reranker_profile(
            "custom/qwen3-reranker-4b",
            "qwen3",
            "qwen3_reranker_docfirst",
        )
        .unwrap();
        assert!(explicit.doc_first);
        assert_eq!(explicit.name, "qwen3_reranker_docfirst");

        let named =
            detect_reranker_profile("org/Qwen3-Reranker-4B-docfirst-mxfp8", "qwen3", "auto")
                .unwrap();
        assert!(named.doc_first);
    }

    #[test]
    fn token_id_cache_tracks_hits_misses_and_dirty_flush() {
        let dir = std::env::temp_dir().join(format!(
            "memstation_tok_dirty_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("tok.mstk");
        let cache = TokenIDCache::new(64);
        assert!(cache.get("absent").is_none());
        assert_eq!(cache.misses(), 1);
        assert_eq!(cache.hits(), 0);

        cache.put_many(vec![
            ("a".to_string(), Arc::new(vec![1, 2])),
            ("b".to_string(), Arc::new(vec![3, 4])),
        ]);
        assert_eq!(cache.dirty_inserts(), 2);
        assert!(cache.get("a").is_some());
        assert_eq!(cache.hits(), 1);
        assert!(cache.should_flush(2, std::time::Duration::ZERO));
        assert!(!cache.should_flush(3, std::time::Duration::ZERO));

        cache.save_to_file(&path, "fp1").unwrap();
        assert_eq!(cache.dirty_inserts(), 0);
        assert!(!cache.should_flush(1, std::time::Duration::ZERO));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn metal_varlen_doc_kv_dequant_and_flash_attn_matches_cpu_reference() {
        use crate::metal::MetalContext;
        use crate::metal::device::{FlashAttnParams, KvDequantVarlenDocParams};
        use half::bf16;

        let ctx = MetalContext::new().expect("MetalContext::new");
        let bsz = 4usize;
        let h_q = 4usize;
        let h_kv = 2usize;
        let head_dim = 128usize;
        let p_static = 5usize;
        let doc_lens = [7usize, 19, 3, 29];
        let l_q = 6usize;
        let max_doc_len = *doc_lens.iter().max().unwrap();
        let max_l_k = p_static + max_doc_len + l_q;
        let gqa_ratio = h_q / h_kv;
        let scale = 1.0f32 / (head_dim as f32).sqrt();

        let mut seed: u64 = 0xD1B5_4A32_D192_ED03;
        let mut next_f32 = || -> f32 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let u = ((seed >> 32) as u32) as f32 / (u32::MAX as f32);
            (u - 0.5) * 1.4
        };

        // Build static_kv [h_kv, p_static, head_dim].
        let static_elems = h_kv * p_static * head_dim;
        let k_static_bf: Vec<u16> = (0..static_elems)
            .map(|_| bf16::from_f32(next_f32()).to_bits())
            .collect();
        let v_static_bf: Vec<u16> = (0..static_elems)
            .map(|_| bf16::from_f32(next_f32()).to_bits())
            .collect();

        // Build per-doc INT8 g64 quantized K/V and concatenated flat buffers.
        let mut k_doc_q = Vec::new();
        let mut k_doc_s = Vec::new();
        let mut v_doc_q = Vec::new();
        let mut v_doc_s = Vec::new();
        let mut doc_q_offs = Vec::new();
        let mut doc_s_offs = Vec::new();
        let mut doc_k_deq_ref: Vec<Vec<f32>> = Vec::new();
        let mut doc_v_deq_ref: Vec<Vec<f32>> = Vec::new();

        for &d_len in &doc_lens {
            doc_q_offs.push(k_doc_q.len() as u32);
            doc_s_offs.push(k_doc_s.len() as u32);
            let n = h_kv * d_len * head_dim;
            let k_src: Vec<u16> = (0..n)
                .map(|_| bf16::from_f32(next_f32()).to_bits())
                .collect();
            let v_src: Vec<u16> = (0..n)
                .map(|_| bf16::from_f32(next_f32()).to_bits())
                .collect();
            let kq = quantize_bf16_to_i8(&k_src, KV_GROUP_SIZE);
            let vq = quantize_bf16_to_i8(&v_src, KV_GROUP_SIZE);
            doc_k_deq_ref.push(
                dequantize_i8_to_bf16(&kq)
                    .into_iter()
                    .map(|b| bf16::from_bits(b).to_f32())
                    .collect(),
            );
            doc_v_deq_ref.push(
                dequantize_i8_to_bf16(&vq)
                    .into_iter()
                    .map(|b| bf16::from_bits(b).to_f32())
                    .collect(),
            );
            k_doc_q.extend_from_slice(&kq.quants);
            k_doc_s.extend_from_slice(&kq.scales);
            v_doc_q.extend_from_slice(&vq.quants);
            v_doc_s.extend_from_slice(&vq.scales);
        }

        // Build query suffix Q [bsz, h_q, l_q, head_dim] and raw qkv_out [bsz*l_q, 2*h_kv*head_dim].
        let q_bf: Vec<u16> = (0..bsz * h_q * l_q * head_dim)
            .map(|_| bf16::from_f32(next_f32()).to_bits())
            .collect();
        let kv_dim = h_kv * head_dim;
        let qkv_bf: Vec<u16> = (0..bsz * l_q * 2 * kv_dim)
            .map(|_| bf16::from_f32(next_f32()).to_bits())
            .collect();
        let ones_head: Vec<u16> = vec![bf16::from_f32(1.0).to_bits(); head_dim];

        // Identity RoPE (cos=1, sin=0) so we directly verify dequant + variable-prefix pack + FlashAttention.
        let half_d = head_dim / 2;
        let cos_tab = vec![1.0f32; (max_l_k + 4) * half_d];
        let sin_tab = vec![0.0f32; (max_l_k + 4) * half_d];
        let mut pos_i32 = Vec::with_capacity(bsz * l_q);
        for &d_len in &doc_lens {
            for l in 0..l_q {
                pos_i32.push((p_static + d_len + l) as i32);
            }
        }
        let doc_lens_i32: Vec<i32> = doc_lens.iter().map(|&d| d as i32).collect();
        let prefix_lens_i32: Vec<i32> = doc_lens.iter().map(|&d| (p_static + d) as i32).collect();

        let b_q = ctx.buffer_from_slice(&q_bf).unwrap();
        let b_qkv = ctx.buffer_from_slice(&qkv_bf).unwrap();
        let b_knorm = ctx.buffer_from_slice(&ones_head).unwrap();
        let b_kst = ctx.buffer_from_slice(&k_static_bf).unwrap();
        let b_vst = ctx.buffer_from_slice(&v_static_bf).unwrap();
        let b_kdq = ctx.buffer_from_slice(&k_doc_q).unwrap();
        let b_kds = ctx.buffer_from_slice(&k_doc_s).unwrap();
        let b_vdq = ctx.buffer_from_slice(&v_doc_q).unwrap();
        let b_vds = ctx.buffer_from_slice(&v_doc_s).unwrap();
        let b_dlens = ctx.buffer_from_slice(&doc_lens_i32).unwrap();
        let b_plens = ctx.buffer_from_slice(&prefix_lens_i32).unwrap();
        let b_qoffs = ctx.buffer_from_slice(&doc_q_offs).unwrap();
        let b_soffs = ctx.buffer_from_slice(&doc_s_offs).unwrap();
        let b_pos = ctx.buffer_from_slice(&pos_i32).unwrap();
        let b_cos = ctx.buffer_from_slice(&cos_tab).unwrap();
        let b_sin = ctx.buffer_from_slice(&sin_tab).unwrap();
        let b_kout = ctx
            .alloc_buffer(bsz * h_kv * max_l_k * head_dim * 2)
            .unwrap();
        let b_vout = ctx
            .alloc_buffer(bsz * h_kv * max_l_k * head_dim * 2)
            .unwrap();
        let b_o = ctx.alloc_buffer(bsz * h_q * l_q * head_dim * 2).unwrap();

        let kvp = KvDequantVarlenDocParams {
            bsz: bsz as u32,
            seq_l: l_q as u32,
            p_static: p_static as u32,
            max_l_k: max_l_k as u32,
            h_kv: h_kv as u32,
            head_dim: head_dim as u32,
            group_size: KV_GROUP_SIZE as u32,
            in_stride: (2 * kv_dim) as u32,
            k_off: 0,
            v_off: kv_dim as u32,
            has_norm: 0,
            sg_per_tg: h_kv as u32,
            eps: 1e-6,
        };
        let fp = FlashAttnParams {
            bsz: bsz as u32,
            h_q: h_q as u32,
            h_kv: h_kv as u32,
            l_q: l_q as u32,
            l_k: max_l_k as u32,
            prefix_len: 0,
            head_dim: head_dim as u32,
            scale,
        };

        let pass = ctx.begin_pass().unwrap();
        pass.dispatch_tg(
            &ctx.core.kv_dequant_i8_pack_varlen_doc,
            &[
                &b_qkv, &b_knorm, &b_kst, &b_vst, &b_kdq, &b_kds, &b_vdq, &b_vds, &b_dlens,
                &b_qoffs, &b_soffs, &b_pos, &b_cos, &b_sin, &b_kout, &b_vout,
            ],
            Some(&kvp),
            (1, max_l_k, bsz),
            (h_kv * 32, 1, 1),
        );
        pass.dispatch_tg(
            &ctx.core.flash_attn_causal_varlen_d128,
            &[&b_q, &b_kout, &b_vout, &b_o, &b_plens],
            Some(&fp),
            (l_q.div_ceil(8), h_q, bsz),
            (256, 1, 1),
        );
        pass.commit_and_wait().unwrap();

        let gpu_o = b_o.as_slice::<u16>(bsz * h_q * l_q * head_dim);

        // Compute exact FP32 CPU causal GQA attention reference for every (b, h_q, q_idx).
        let mut max_err = 0.0f32;
        for b in 0..bsz {
            let d_len = doc_lens[b];
            let pref = p_static + d_len;
            let total_k = pref + l_q;
            for hq in 0..h_q {
                let hkv = hq / gqa_ratio;
                // Assemble exact K/V for (b, hkv, 0..total_k)
                let mut k_seq = vec![0.0f32; total_k * head_dim];
                let mut v_seq = vec![0.0f32; total_k * head_dim];
                for pl in 0..p_static {
                    let src = (hkv * p_static + pl) * head_dim;
                    for d in 0..head_dim {
                        k_seq[pl * head_dim + d] = bf16::from_bits(k_static_bf[src + d]).to_f32();
                        v_seq[pl * head_dim + d] = bf16::from_bits(v_static_bf[src + d]).to_f32();
                    }
                }
                for dl in 0..d_len {
                    let src = (hkv * d_len + dl) * head_dim;
                    for d in 0..head_dim {
                        k_seq[(p_static + dl) * head_dim + d] = doc_k_deq_ref[b][src + d];
                        v_seq[(p_static + dl) * head_dim + d] = doc_v_deq_ref[b][src + d];
                    }
                }
                for l in 0..l_q {
                    let t = b * l_q + l;
                    let k_src = t * (2 * kv_dim) + hkv * head_dim;
                    let v_src = t * (2 * kv_dim) + kv_dim + hkv * head_dim;
                    for d in 0..head_dim {
                        k_seq[(pref + l) * head_dim + d] =
                            bf16::from_bits(qkv_bf[k_src + d]).to_f32();
                        v_seq[(pref + l) * head_dim + d] =
                            bf16::from_bits(qkv_bf[v_src + d]).to_f32();
                    }
                }

                for qi in 0..l_q {
                    let q_base = (((b * h_q + hq) * l_q) + qi) * head_dim;
                    let valid_k = pref + qi + 1;
                    let mut scores = vec![0.0f32; valid_k];
                    let mut m = f32::NEG_INFINITY;
                    for kp in 0..valid_k {
                        let mut dot = 0.0f32;
                        for d in 0..head_dim {
                            dot += bf16::from_bits(q_bf[q_base + d]).to_f32()
                                * k_seq[kp * head_dim + d];
                        }
                        let sc = dot * scale;
                        scores[kp] = sc;
                        if sc > m {
                            m = sc;
                        }
                    }
                    let mut l_sum = 0.0f32;
                    for sc in &mut scores {
                        *sc = (*sc - m).exp();
                        l_sum += *sc;
                    }
                    for d in 0..head_dim {
                        let mut acc = 0.0f32;
                        for kp in 0..valid_k {
                            acc += (scores[kp] / l_sum) * v_seq[kp * head_dim + d];
                        }
                        let gpu_val = bf16::from_bits(gpu_o[q_base + d]).to_f32();
                        let err = (gpu_val - acc).abs();
                        if err > max_err {
                            max_err = err;
                        }
                    }
                }
            }
        }
        assert!(
            max_err < 0.02,
            "batched varlen doc-KV Metal kernel mismatch vs FP32 reference: max_err={max_err}"
        );
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    #[ignore = "requires local HF cache with Qwen3-Reranker-4B-mxfp8 on Apple Silicon"]
    fn live_m5_max_batched_doc_first_kv_speedup_and_parity() {
        use crate::metal::MetalContext;

        let model_4b = "mlx-community/Qwen3-Reranker-4B-mxfp8";
        if lookup_local_hf_snapshot(model_4b).is_none() {
            eprintln!("skipping: {model_4b} not in local HF cache");
            return;
        }

        let ctx = Arc::new(MetalContext::new().expect("MetalContext"));
        let query = "Which local GPU cache optimization eliminates repeated model weight sweeps across cached documents?";
        let filler_a = "Apple Silicon unified memory allows zero-copy sharing between CPU preparation and Metal compute pipelines, avoiding PCIe transfer bottlenecks while executing INT8 group-64 quantized tensor operations efficiently. ";
        let filler_b = "MemStation stores long-term episodic memories, semantic facts, and key memories across structured PostgreSQL tables paired with pgvector embeddings and two-level Redis invalidation pub/sub channels. ";

        // 12 heterogeneous-length documents spanning ~260 to ~620 tokens each.
        let docs: Vec<String> = (0..12)
            .map(|i| {
                let reps = 6 + (i % 7) * 2;
                let mut text = format!("Document #{i} technical report: ");
                for r in 0..reps {
                    text.push_str(if (i + r) % 2 == 0 { filler_a } else { filler_b });
                }
                if i == 3 || i == 9 {
                    text.push_str(" Specifically, batched variable-prefix Metal FlashAttention with on-GPU INT8 Doc-KV dequantization packs all B cached documents into one single Metal command buffer so the 4B weights are swept once instead of B times.");
                }
                text
            })
            .collect();

        // 1. Direct full-prefill Doc-First reference (no Doc-KV caching -> full NAX W8A8 prefill).
        let dir_ref = std::env::temp_dir().join(format!(
            "memstation_docfirst_bench_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let ref_cfg = RerankEngineConfig {
            alias: "4b-docfirst-ref".to_string(),
            profile: "qwen3_reranker_docfirst".to_string(),
            use_prefix_cache: true,
            doc_kv_min_tokens: 999_999, // forces full direct NAX W8A8 prefill baseline
            cache_dir: None,
            ..RerankEngineConfig::new(model_4b)
        };
        let eng_ref = RerankEngine::load(ref_cfg, ctx.clone()).expect("load ref engine");
        let prep_ref = eng_ref.prepare(query, &docs).unwrap();
        // Warmup once, then time steady-state full NAX W8A8 prefill.
        let _ = eng_ref.score_prepared(&prep_ref).unwrap();
        let t_direct = Instant::now();
        let (ref_scores, ref_meta) = eng_ref.score_prepared(&prep_ref).unwrap();
        let direct_ms = t_direct.elapsed().as_secs_f64() * 1000.0;
        drop(eng_ref);

        // 2. Batched GPU INT8 Doc-KV engine (L1 RAM + L2 NVMe).
        let cached_cfg = RerankEngineConfig {
            alias: "4b-docfirst-kv".to_string(),
            profile: "qwen3_reranker_docfirst".to_string(),
            use_prefix_cache: true,
            doc_kv_min_tokens: 128,
            cache_dir: Some(dir_ref.clone()),
            ..RerankEngineConfig::new(model_4b)
        };
        let eng_kv = RerankEngine::load(cached_cfg, ctx).expect("load kv engine");
        let prep_kv = eng_kv.prepare(query, &docs).unwrap();

        // Cold fill (prefills all 12 docs + quantizes INT8 + writes .mskv to NVMe + batched query pass).
        let t_cold = Instant::now();
        let (cold_scores, cold_meta) = eng_kv.score_prepared(&prep_kv).unwrap();
        let cold_ms = t_cold.elapsed().as_secs_f64() * 1000.0;

        // Hot L1 RAM Batched GPU INT8 Doc-KV pass (1 single Metal command buffer!).
        let t_ram = Instant::now();
        let (ram_scores, ram_meta) = eng_kv.score_prepared(&prep_kv).unwrap();
        let ram_ms = t_ram.elapsed().as_secs_f64() * 1000.0;

        // Cold-RAM / Warm-NVMe parallel read + Batched GPU INT8 Doc-KV pass!
        eng_kv.clear_doc_kv_ram_only();
        let t_nvme = Instant::now();
        let (nvme_scores, nvme_meta) = eng_kv.score_prepared(&prep_kv).unwrap();
        let nvme_ms = t_nvme.elapsed().as_secs_f64() * 1000.0;

        let max_diff_ram = ref_scores
            .iter()
            .zip(ram_scores.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f64, f64::max);
        let mae_ram = ref_scores
            .iter()
            .zip(ram_scores.iter())
            .map(|(a, b)| (a - b).abs())
            .sum::<f64>()
            / (ref_scores.len() as f64);
        let max_diff_nvme = ram_scores
            .iter()
            .zip(nvme_scores.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f64, f64::max);

        let kv_stats = eng_kv.doc_kv_stats().expect("doc_kv_stats");
        println!(
            "=== M5 Max Qwen3-Reranker-4B-mxfp8 Batched Doc-KV Benchmark (12 docs, {} doc_tokens) ===",
            ref_meta.doc_tokens
        );
        println!(
            "  Direct NAX W8A8 full prefill : {direct_ms:7.2} ms (batches={})",
            ref_meta.batches
        );
        println!(
            "  Doc-KV Cold fill + NVMe save : {cold_ms:7.2} ms (batches={})",
            cold_meta.batches
        );
        println!(
            "  Doc-KV Hot L1 RAM batched    : {ram_ms:7.2} ms (batches={}, speedup={:.2}x)",
            ram_meta.batches,
            direct_ms / ram_ms.max(0.01)
        );
        println!(
            "  Doc-KV Cold-RAM L2 NVMe batch: {nvme_ms:7.2} ms (batches={}, speedup={:.2}x)",
            nvme_meta.batches,
            direct_ms / nvme_ms.max(0.01)
        );
        println!(
            "  Parity vs Direct BF16/NAX    : MAE={mae_ram:.5}, max_abs_diff={max_diff_ram:.5} | RAM vs NVMe diff={max_diff_nvme:.6}"
        );
        println!("  Doc-KV Store Stats           : {kv_stats:?}");

        assert_eq!(
            ram_meta.batches, 1,
            "all 12 cached docs must execute in 1 single Metal pass"
        );
        assert_eq!(nvme_meta.batches, 1);
        assert!(
            max_diff_ram < 0.03,
            "batched INT8 Doc-KV must closely match direct prefill: max_diff={max_diff_ram}"
        );
        assert!(
            max_diff_nvme < 1e-6,
            "L2 NVMe restored Doc-KV must be bit-identical to L1 RAM: diff={max_diff_nvme}"
        );
        assert_eq!(cold_scores.len(), 12);
        assert!(kv_stats.ram_hits >= 12);
        assert!(kv_stats.disk_hits >= 12);

        let _ = std::fs::remove_dir_all(&dir_ref);
    }
}
