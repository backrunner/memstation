import type { SystemRuntimeConfig } from '#lib/types.ts';
import { isPositiveInteger } from './validation.ts';

type CandidateSettings = Pick<SystemRuntimeConfig,
  'rerank_candidate_multiplier' | 'rerank_min_candidates' | 'rerank_max_candidates'>;

export function rerankCandidateErrors(settings: CandidateSettings): Record<string, string> {
  const errors: Record<string, string> = {};
  const { rerank_candidate_multiplier: multiplier, rerank_min_candidates: min, rerank_max_candidates: max } = settings;
  if (!isPositiveInteger(multiplier) || multiplier > 16) {
    errors['runtime.rerank_candidate_multiplier'] = 'Use an integer between 1 and 16.';
  }
  if (!isPositiveInteger(min) || min > 200) {
    errors['runtime.rerank_min_candidates'] = 'Use an integer between 1 and 200.';
  }
  if (!isPositiveInteger(max) || max > 200) {
    errors['runtime.rerank_max_candidates'] = 'Use an integer between 1 and 200.';
  } else if (!errors['runtime.rerank_min_candidates'] && max < min) {
    errors['runtime.rerank_max_candidates'] = 'Max candidates must be greater than or equal to min candidates.';
  }
  return errors;
}

export const rerankProviders = [
  { value: 'disabled', label: 'Disabled' },
  { value: 'mlx', label: 'Local MLX (Apple Silicon)' },
  { value: 'cohere', label: 'Cohere' },
  { value: 'jina', label: 'Jina' },
  { value: 'openrouter', label: 'OpenRouter' },
  { value: 'rerank_compatible', label: 'Local / compatible rerank API' }
];

export function parseRerankModel(value: string): { provider: string; model: string } {
  if (!value.trim()) return { provider: 'disabled', model: '' };
  const index = value.indexOf(':');
  if (index >= 0) {
    const provider = value.slice(0, index).trim().toLowerCase();
    if (rerankProviders.some((item) => item.value === provider && provider !== 'disabled')) {
      return { provider, model: value.slice(index + 1) };
    }
  }
  return { provider: 'unknown', model: value };
}

export function providerLabel(value: string): string {
  return rerankProviders.find((item) => item.value === value)?.label ?? value;
}

export function rerankKeyOptional(value: string): boolean {
  return value === 'rerank_compatible' || value === 'mlx';
}

export function isManagedLocalRerankProvider(value: string): boolean {
  return value === 'mlx';
}

export function suggestStage2RerankModel(
  stage1Value: string,
  localRerank?: { mlx_supported?: boolean; cached_models?: string[] }
): string {
  const stage1 = parseRerankModel(stage1Value);
  const cached = localRerank?.cached_models ?? [];
  if (localRerank?.mlx_supported) {
    const alternate = cached.find((modelId) => modelId !== stage1.model.trim());
    if (alternate) {
      return `mlx:${alternate}`;
    }
    if (cached[0]) {
      return `mlx:${cached[0]}`;
    }
    return 'mlx:';
  }
  return 'cohere:';
}
