import { describe, expect, it } from 'vitest';
import { parseRerankModel, rerankKeyOptional, suggestStage2RerankModel } from './rerank.ts';

describe('rerank model references', () => {
  it('preserves namespaces and tags after the canonical provider separator', () => {
    for (const value of ['openrouter:qwen/model:free']) {
      expect(parseRerankModel(value)).toEqual({ provider: 'openrouter', model: 'qwen/model:free' });
    }
    expect(parseRerankModel('mlx:mlx-community/Qwen3-Reranker-4B-mxfp8')).toEqual({
      provider: 'mlx',
      model: 'mlx-community/Qwen3-Reranker-4B-mxfp8'
    });
    expect(parseRerankModel('mlx:/models/custom-reranker')).toEqual({
      provider: 'mlx',
      model: '/models/custom-reranker'
    });
    expect(parseRerankModel('rerank_compatible:owner/model:Q8_0')).toEqual({ provider: 'rerank_compatible', model: 'owner/model:Q8_0' });
  });
  it('does not silently disable unknown saved values', () => {
    expect(parseRerankModel('')).toEqual({ provider: 'disabled', model: '' });
    for (const value of ['openrouter/qwen/model:free','jina_ai:model','rerank-compatible:model']) expect(parseRerankModel(value)).toEqual({provider:'unknown',model:value});
    expect(parseRerankModel('future:model')).toEqual({ provider: 'unknown', model: 'future:model' });
    expect(rerankKeyOptional('mlx')).toBe(true);
    expect(rerankKeyOptional('rerank_compatible')).toBe(true);
    expect(rerankKeyOptional('openrouter')).toBe(false);
  });

  it('suggests an alternate cached MLX model for stage 2 when available', () => {
    expect(
      suggestStage2RerankModel('mlx:mlx-community/Qwen3-Reranker-0.6B-mxfp8', {
        mlx_supported: true,
        cached_models: [
          'mlx-community/Qwen3-Reranker-0.6B-mxfp8',
          'mlx-community/Qwen3-Reranker-4B-mxfp8'
        ]
      })
    ).toBe('mlx:mlx-community/Qwen3-Reranker-4B-mxfp8');

    expect(
      suggestStage2RerankModel('cohere:rerank-v3.5', {
        mlx_supported: false,
        cached_models: []
      })
    ).toBe('cohere:');
  });
});
