<script lang="ts">
  import SelectField from '#lib/components/ui/SelectField.svelte';
  import TextInputField from '#lib/components/ui/TextInputField.svelte';
  import { isManagedLocalRerankProvider, parseRerankModel, rerankProviders } from '#lib/forms/rerank.ts';
  import type { LocalRerankStatus } from '#lib/types.ts';

  let {
    value = $bindable(''),
    error = '',
    localRerank = undefined,
    providerLabel = 'Rerank provider',
    modelLabel = 'Rerank model',
    allowDisable = true,
    showLocalStatus = true
  }: {
    value?: string;
    error?: string;
    localRerank?: LocalRerankStatus;
    providerLabel?: string;
    modelLabel?: string;
    allowDisable?: boolean;
    showLocalStatus?: boolean;
  } = $props();

  const parsed = $derived(parseRerankModel(value));
  const baseItems = $derived(
    allowDisable ? rerankProviders : rerankProviders.filter((item) => item.value !== 'disabled')
  );
  const items = $derived(
    parsed.provider === 'unknown'
      ? [...baseItems, { value: 'unknown', label: 'Unrecognized provider' }]
      : baseItems
  );
  const cachedModels = $derived(localRerank?.cached_models ?? []);

  const placeholder = $derived.by(() => {
    switch (parsed.provider) {
      case 'mlx':
        return 'mlx-community/Qwen3-Reranker-4B-mxfp8 or /path/to/mlx-model';
      case 'cohere':
        return 'rerank-v3.5';
      case 'jina':
        return 'jina-reranker-v2-base-multilingual';
      case 'openrouter':
        return 'vendor/model-id';
      default:
        return 'Model ID';
    }
  });

  const help = $derived.by(() => {
    switch (parsed.provider) {
      case 'mlx':
        return 'Enter any Hugging Face MLX reranker repo ID or local MLX model directory (Qwen3-Reranker, mxbai-rerank-v2, BGE-Reranker-v2-Gemma, or custom causal MLX rerankers).';
      case 'openrouter':
        return 'Enter the full OpenRouter model ID, including its vendor prefix.';
      default:
        return '';
    }
  });

  const mlxStatusSummary = $derived.by(() => {
    if (!showLocalStatus || parsed.provider !== 'mlx' || !localRerank) return '';
    if (!localRerank.mlx_supported) {
      return 'Local MLX requires macOS Apple Silicon (darwin/arm64). Choose Cohere, Jina, OpenRouter, or a compatible rerank API on this host.';
    }
    const resident = localRerank.active_models?.length
      ? localRerank.active_models
      : localRerank.active_model
        ? [localRerank.active_model]
        : [];
    if (localRerank.state === 'ready' && resident.length > 0) {
      const details = [localRerank.device, resident.length === 1 ? localRerank.profile : `${resident.length} resident`].filter(Boolean).join(' · ');
      return `Active local MLX: ${resident.join(' → ')}${details ? ` (${details})` : ''}`;
    }
    if (localRerank.state === 'error' && localRerank.error) {
      return `Local MLX error: ${localRerank.error}`;
    }
    return 'Managed local MLX runtime is idle — saves will load and hot-swap the selected model automatically.';
  });

  function changeProvider(provider: string) {
    if (provider === 'disabled') {
      value = '';
      return;
    }
    if (provider === 'mlx') {
      const current = parsed.provider === 'mlx' ? parsed.model : '';
      const suggested = current || localRerank?.active_model || cachedModels[0] || '';
      value = `mlx:${suggested}`;
      return;
    }
    const keptModel = parsed.provider === provider ? parsed.model : '';
    value = `${provider}:${keptModel}`;
  }

  function pickCachedModel(modelId: string) {
    value = `mlx:${modelId}`;
  }
</script>

<div class="rerank-model-fields">
  <SelectField label={providerLabel} value={parsed.provider} {items} onValueChange={changeProvider} />
  <TextInputField
    label={modelLabel}
    value={parsed.model}
    disabled={parsed.provider === 'disabled'}
    {placeholder}
    {help}
    {error}
    oninput={(event) => {
      value = parsed.provider === 'unknown' ? event.currentTarget.value : `${parsed.provider}:${event.currentTarget.value}`;
    }}
  />

  {#if parsed.provider === 'mlx'}
    {#if mlxStatusSummary}
      <div class="rerank-mlx-status" class:is-warning={localRerank && (!localRerank.mlx_supported || localRerank.state === 'error')}>
        {mlxStatusSummary}
      </div>
    {/if}
    {#if cachedModels.length > 0}
      <div class="rerank-cached-models">
        <span class="rerank-cached-label">Cached local MLX models:</span>
        <div class="rerank-chip-list">
          {#each cachedModels as modelId}
            <button
              type="button"
              class="rerank-model-chip"
              class:is-active={parsed.model.trim() === modelId}
              onclick={() => pickCachedModel(modelId)}
            >
              {modelId}
            </button>
          {/each}
        </div>
      </div>
    {/if}
  {:else if parsed.provider !== 'disabled' && !isManagedLocalRerankProvider(parsed.provider)}
    <a class="rerank-provider-link" href="/settings/providers">Configure provider endpoint and credentials</a>
  {/if}
</div>

<style>
  .rerank-model-fields {
    display: grid;
    grid-column: 1 / -1;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 1rem;
  }

  .rerank-provider-link {
    grid-column: 1 / -1;
    font-size: 0.875rem;
    width: fit-content;
    text-underline-offset: 3px;
  }

  .rerank-mlx-status {
    grid-column: 1 / -1;
    font-size: 0.8125rem;
    color: var(--text-muted, #52525b);
  }

  .rerank-mlx-status.is-warning {
    color: var(--warning, #b45309);
  }

  .rerank-cached-models {
    grid-column: 1 / -1;
    display: flex;
    flex-direction: column;
    gap: 0.5rem;
  }

  .rerank-cached-label {
    font-size: 0.8125rem;
    color: var(--text-muted, #52525b);
  }

  .rerank-chip-list {
    display: flex;
    flex-wrap: wrap;
    gap: 0.5rem;
  }

  .rerank-model-chip {
    padding: 0.3125rem 0.625rem;
    font-size: 0.8125rem;
    font-family: var(--font-mono, ui-monospace, SFMono-Regular, Menlo, monospace);
    border-radius: 8px;
    border: 1px solid var(--border, #e4e4e7);
    background: var(--surface, #ffffff);
    color: var(--text, #18181b);
    cursor: pointer;
    transition: border-color 120ms ease, background-color 120ms ease;
  }

  .rerank-model-chip:hover {
    border-color: var(--accent, #2563eb);
  }

  .rerank-model-chip.is-active {
    border-color: var(--accent, #2563eb);
    background: color-mix(in srgb, var(--accent, #2563eb) 10%, transparent);
    font-weight: 500;
  }

  @media (max-width: 640px) {
    .rerank-model-fields {
      grid-template-columns: minmax(0, 1fr);
    }
  }
</style>
