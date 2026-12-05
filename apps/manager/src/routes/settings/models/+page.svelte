<svelte:options runes={false} />

<script lang="ts">
  import Button from '#lib/components/ui/Button.svelte';
  import { onMount } from 'svelte';

  import { fetchConfig, saveConfig } from '#lib/api/client.ts';
  import PageHeader from '#lib/components/layout/PageHeader.svelte';
  import RerankModelField from '#lib/components/settings/RerankModelField.svelte';
  import SwitchField from '#lib/components/ui/SwitchField.svelte';
  import TextInputField from '#lib/components/ui/TextInputField.svelte';
  import { parseRerankModel, suggestStage2RerankModel } from '#lib/forms/rerank.ts';
  import { isNonNegativeInteger, isPositiveInteger } from '#lib/forms/validation.ts';
  import {
    buildSessionDraftKey,
    clearSessionDraft,
    draftsEqual,
    readSessionDraft,
    useSessionDraftPersistence,
    useSessionDraftUnloadWarning,
    writeSessionDraft
  } from '#lib/stores/session-drafts.ts';
  import { selectedTarget, targetState } from '#lib/stores/targets.ts';
  import type { AdminConfigPayload, LocalRerankStatus, ProviderSetPayload, ProviderSummary, SystemRuntimeConfig } from '#lib/types.ts';

  type ProviderScope = 'gateway' | 'internal' | 'embedding' | 'rerank';
  type ModelSettingsDraft = {
    chatModel: string;
    summaryModel: string;
    analysisModel: string;
    embeddingModel: string;
    rerankModel: string;
    rerankStage2Model: string;
    rerankCascadeTopK: number;
    toolWriteEnabled: boolean;
    maxInjectionTokens: number;
  };

  const modelDraftVersion = 3;

  let loading = true;
  let saving = false;
  let error = '';
  let success = '';
  let lastLoadKey = '';
  let payload: AdminConfigPayload = {};
  let chatModel = '';
  let summaryModel = '';
  let analysisModel = '';
  let embeddingModel = '';
  let rerankModel = '';
  let rerankStage2Model = '';
  let rerankCascadeTopK = 20;
  let twoStageRerank = false;
  let localRerank: LocalRerankStatus | undefined = undefined;
  let toolWriteEnabled = false;
  let maxInjectionTokens = 0;
  let fieldErrors: Record<string, string> = {};
  let activeDraftKey = '';
  let draftReady = false;
  let hydratingDraft = false;
  let savedDraft = emptyModelDraft();
  let currentDraft = emptyModelDraft();

  const providerScopeOrder: ProviderScope[] = ['gateway', 'internal', 'embedding', 'rerank'];

  onMount(async () => {
    await loadConfig();
  });

  $: loadKey = `${$selectedTarget?.id ?? 'none'}:${$targetState.session.authenticated ? 'auth' : 'anon'}`;
  $: modelDraftKey = buildSessionDraftKey('settings.models', $selectedTarget?.id);
  $: if (loadKey !== lastLoadKey && !$targetState.session.checking) {
    lastLoadKey = loadKey;
    void loadConfig();
  }
  $: stage1RerankEnabled = parseRerankModel(rerankModel).provider !== 'disabled';
  $: if (!stage1RerankEnabled && (twoStageRerank || rerankStage2Model !== '')) {
    twoStageRerank = false;
    rerankStage2Model = '';
  }
  $: if (twoStageRerank && stage1RerankEnabled && !rerankStage2Model.trim()) {
    rerankStage2Model = suggestStage2RerankModel(rerankModel, localRerank);
  }
  $: if (!twoStageRerank && rerankStage2Model !== '') {
    rerankStage2Model = '';
  }
  $: currentDraft = {
    chatModel,
    summaryModel,
    analysisModel,
    embeddingModel,
    rerankModel,
    rerankStage2Model,
    rerankCascadeTopK,
    toolWriteEnabled,
    maxInjectionTokens
  };
  $: if (draftReady && activeDraftKey && !hydratingDraft) {
    if (draftsEqual(currentDraft, savedDraft)) {
      clearSessionDraft(activeDraftKey);
    } else {
      writeSessionDraft(activeDraftKey, modelDraftVersion, currentDraft);
    }
  }

  useSessionDraftUnloadWarning(
    () => draftReady && !draftsEqual(currentDraft, savedDraft),
    'These model settings have unsaved changes. Closing or reloading the page will discard the draft kept in this tab.'
  );

  useSessionDraftPersistence(() => {
    if (!activeDraftKey) {
      return;
    }
    const snapshot = captureDraft();
    if (draftsEqual(snapshot, savedDraft)) {
      clearSessionDraft(activeDraftKey);
      return;
    }
    writeSessionDraft(activeDraftKey, modelDraftVersion, snapshot);
  });

  function emptyModelDraft(): ModelSettingsDraft {
    return {
      chatModel: '',
      summaryModel: '',
      analysisModel: '',
      embeddingModel: '',
      rerankModel: '',
      rerankStage2Model: '',
      rerankCascadeTopK: 20,
      toolWriteEnabled: false,
      maxInjectionTokens: 0
    };
  }

  function captureDraft(): ModelSettingsDraft {
    return {
      chatModel,
      summaryModel,
      analysisModel,
      embeddingModel,
      rerankModel,
      rerankStage2Model,
      rerankCascadeTopK,
      toolWriteEnabled,
      maxInjectionTokens
    };
  }

  function applyDraft(draft: ModelSettingsDraft | null): void {
    if (!draft) {
      return;
    }
    chatModel = draft.chatModel;
    summaryModel = draft.summaryModel;
    analysisModel = draft.analysisModel;
    embeddingModel = draft.embeddingModel;
    rerankModel = draft.rerankModel ?? '';
    rerankStage2Model = draft.rerankStage2Model ?? '';
    rerankCascadeTopK = Number(draft.rerankCascadeTopK ?? 20);
    twoStageRerank = Boolean(rerankStage2Model.trim());
    toolWriteEnabled = draft.toolWriteEnabled;
    maxInjectionTokens = draft.maxInjectionTokens;
  }

  async function loadConfig(): Promise<void> {
    if (!$selectedTarget || !$targetState.session.authenticated) {
      loading = false;
      draftReady = false;
      return;
    }
    loading = true;
    error = '';
    success = '';
    try {
      payload = await fetchConfig($selectedTarget);
      const runtimeCfg = payload.runtime as SystemRuntimeConfig | undefined;
      chatModel = String(payload.chat_model ?? '');
      summaryModel = String(payload.summary_model ?? '');
      analysisModel = String(payload.analysis_model ?? '');
      embeddingModel = String(payload.embedding_model ?? '');
      rerankModel = String(runtimeCfg?.rerank_model ?? '');
      rerankStage2Model = String(runtimeCfg?.rerank_stage2_model ?? '');
      rerankCascadeTopK = Number(runtimeCfg?.rerank_cascade_top_k ?? 20);
      twoStageRerank = Boolean(rerankStage2Model.trim());
      localRerank = payload.local_rerank;
      toolWriteEnabled = Boolean(payload.tool_write_enabled);
      maxInjectionTokens = Number(payload.max_injection_tokens ?? 0);
      savedDraft = captureDraft();
      activeDraftKey = modelDraftKey;
      hydratingDraft = true;
      applyDraft(readSessionDraft<ModelSettingsDraft>(modelDraftKey, modelDraftVersion));
      hydratingDraft = false;
      draftReady = true;
    } catch (cause) {
      error = cause instanceof Error ? cause.message : 'Failed to load config';
    } finally {
      loading = false;
    }
  }

  async function persist(): Promise<void> {
    if (!$selectedTarget) {
      return;
    }
    fieldErrors = {};
    if (!isNonNegativeInteger(maxInjectionTokens)) {
      fieldErrors.maxInjectionTokens = 'Use a non-negative integer.';
      return;
    }
    const parsedRerank = parseRerankModel(rerankModel);
    if (parsedRerank.provider !== 'disabled' && !parsedRerank.model.trim()) {
      fieldErrors.rerankModel = 'Enter a rerank model ID or select Disabled.';
      return;
    }
    const effectiveStage2 = twoStageRerank ? rerankStage2Model.trim() : '';
    if (twoStageRerank) {
      const parsedStage2 = parseRerankModel(effectiveStage2);
      if (parsedStage2.provider === 'disabled' || !parsedStage2.model.trim()) {
        fieldErrors.rerankStage2Model = 'Enter a Stage-2 rerank model ID or disable two-stage cascade.';
        return;
      }
      if (!isPositiveInteger(rerankCascadeTopK) || Number(rerankCascadeTopK) > 200) {
        fieldErrors.rerankCascadeTopK = 'Use an integer between 1 and 200.';
        return;
      }
    }
    saving = true;
    error = '';
    success = '';
    try {
      const nextPayload: Record<string, unknown> = {
        chat_model: chatModel,
        summary_model: summaryModel,
        analysis_model: analysisModel,
        embedding_model: embeddingModel,
        tool_write_enabled: toolWriteEnabled,
        max_injection_tokens: maxInjectionTokens,
        runtime: {
          rerank_model: rerankModel.trim(),
          rerank_stage2_model: effectiveStage2,
          rerank_cascade_top_k: Number(rerankCascadeTopK)
        }
      };
      payload = await saveConfig($selectedTarget, nextPayload);
      const runtimeCfg = payload.runtime as SystemRuntimeConfig | undefined;
      chatModel = String(payload.chat_model ?? '');
      summaryModel = String(payload.summary_model ?? '');
      analysisModel = String(payload.analysis_model ?? '');
      embeddingModel = String(payload.embedding_model ?? '');
      rerankModel = String(runtimeCfg?.rerank_model ?? '');
      rerankStage2Model = String(runtimeCfg?.rerank_stage2_model ?? '');
      rerankCascadeTopK = Number(runtimeCfg?.rerank_cascade_top_k ?? 20);
      twoStageRerank = Boolean(rerankStage2Model.trim());
      localRerank = payload.local_rerank;
      toolWriteEnabled = Boolean(payload.tool_write_enabled);
      maxInjectionTokens = Number(payload.max_injection_tokens ?? 0);
      savedDraft = captureDraft();
      if (activeDraftKey) {
        clearSessionDraft(activeDraftKey);
      }
      success = 'Configuration saved to the selected target.';
    } catch (cause) {
      error = cause instanceof Error ? cause.message : 'Failed to save config';
    } finally {
      saving = false;
    }
  }

  function normalizeProviderSets(configPayload: Record<string, unknown>): Record<ProviderScope, ProviderSummary[]> {
    const sets = (configPayload.provider_sets ?? {}) as ProviderSetPayload;
    return {
      gateway: sets.gateway ?? ((configPayload.providers as ProviderSummary[] | undefined) ?? []),
      internal: sets.internal ?? [],
      embedding: sets.embedding ?? [],
      rerank: sets.rerank ?? []
    };
  }

  function scopeTitle(scope: ProviderScope): string {
    switch (scope) {
      case 'gateway':
        return 'Gateway';
      case 'internal':
        return 'Internal';
      case 'embedding':
        return 'Embedding';
      case 'rerank':
        return 'Rerank';
    }
  }

  function scopeSummary(scope: ProviderScope): string {
    if (scope === 'embedding' || scope === 'rerank') {
      return 'Selection follows the configured model namespace.';
    }
    return 'Requests route to the selected default provider.';
  }

  $: providerSets = normalizeProviderSets(payload);
  $: providerScopeCards = providerScopeOrder.map((scope) => ({
    scope,
    title: scopeTitle(scope),
    providers: providerSets[scope] ?? [],
    defaultProvider:
      scope === 'gateway'
        ? String(payload.default_provider ?? '')
        : scope === 'internal'
          ? String(payload.internal_default_provider ?? '')
          : ''
  }));
</script>

<section class="page-stack">
  <PageHeader title="Models" />

  {#if !$targetState.session.authenticated}
    <div class="notice-card">Connect this target to modify runtime settings.</div>
  {:else if error}
    <div class="error-state">{error}</div>
  {:else if loading}
    <div class="notice-card">Loading config…</div>
  {:else}
    {#if success}
      <div class="notice-card is-success">{success}</div>
    {/if}

    <div class="page-columns models-columns">
      <div class="page-column">
        <section class="card page-stack">
          <div class="page-header">
            <div class="page-header-meta">
              <h2 class="section-title">Model defaults</h2>
            </div>
          </div>

          <div class="form-grid two-up">
            <TextInputField label="Chat model" bind:value={chatModel} />
            <TextInputField label="Summary model" bind:value={summaryModel} />
            <TextInputField label="Analysis model" bind:value={analysisModel} />
            <TextInputField
              label="Embedding model"
              bind:value={embeddingModel}
              placeholder={localRerank?.mlx_supported ? 'text-embedding-3-large or mlx:mlx-community/Qwen3-Embedding-0.6B-mxfp8' : 'text-embedding-3-large'}
              help={
                localRerank?.mlx_supported
                  ? localRerank.active_embed_model
                    ? `Active local MLX embedding: ${localRerank.active_embed_model}${localRerank.embed_dimensions ? ` (${localRerank.embed_dimensions}d)` : ''}${localRerank.device ? ` · ${localRerank.device}` : ''}. Changing embedding models requires a memory generation rebuild.`
                    : 'Use an OpenAI-compatible model or prefix with mlx: on Apple Silicon (e.g. mlx:mlx-community/Qwen3-Embedding-0.6B-mxfp8). Changing embedding models requires a rebuild.'
                  : ''
              }
            />
            {#if localRerank?.mlx_supported && (localRerank.cached_embed_models?.length ?? 0) > 0}
              <div class="embed-cached-models field-span-2">
                <span class="helper-text">Cached local MLX embedding models:</span>
                <div class="embed-chip-list">
                  {#each localRerank.cached_embed_models ?? [] as modelId}
                    <button
                      type="button"
                      class="embed-model-chip"
                      class:is-active={embeddingModel.trim() === `mlx:${modelId}`}
                      onclick={() => {
                        embeddingModel = `mlx:${modelId}`;
                      }}
                    >
                      mlx:{modelId}
                    </button>
                  {/each}
                </div>
              </div>
            {/if}
            <RerankModelField
              bind:value={rerankModel}
              {localRerank}
              providerLabel={twoStageRerank ? 'Stage-1 rerank provider' : 'Rerank provider'}
              modelLabel={twoStageRerank ? 'Stage-1 rerank model' : 'Rerank model'}
              error={fieldErrors.rerankModel}
            />
            <SwitchField
              label="Two-stage cascade rerank"
              fieldClass="field-span-2"
              help="Filter all candidates with a fast Stage-1 model, then refine the top K with a higher-precision Stage-2 model (local MLX or online)."
              disabled={!stage1RerankEnabled}
              bind:checked={twoStageRerank}
            />
            {#if twoStageRerank && stage1RerankEnabled}
              <RerankModelField
                bind:value={rerankStage2Model}
                {localRerank}
                providerLabel="Stage-2 rerank provider"
                modelLabel="Stage-2 rerank model"
                allowDisable={false}
                showLocalStatus={false}
                error={fieldErrors.rerankStage2Model}
              />
              <TextInputField
                label="Cascade top K"
                help="Top Stage-1 candidates promoted into Stage-2 refinement (1–200)."
                fieldClass="field-span-2"
                bind:value={rerankCascadeTopK}
                type="number"
                min="1"
                max="200"
                error={fieldErrors.rerankCascadeTopK}
              />
            {/if}
            <TextInputField
              label="Max injection tokens"
              fieldClass="field-span-2"
              bind:value={maxInjectionTokens}
              type="number"
              min="0"
              error={fieldErrors.maxInjectionTokens}
            />
            <SwitchField
              label="Tool writes"
              fieldClass="field-span-2"
              help="Allow model-triggered memory writes for users inheriting the deployment default."
              bind:checked={toolWriteEnabled}
            />
          </div>

          <div class="form-actions">
              <Button class="btn-primary" type="button" disabled={saving} onclick={persist}>
              {saving ? 'Saving…' : 'Save settings'}
            </Button>
          </div>
        </section>
      </div>

      <div class="page-column">
        <section class="card page-stack">
          <div class="page-header">
            <div class="page-header-meta">
              <h2 class="section-title">Provider routes</h2>
            </div>
            <a class="btn-secondary btn-sm" href="/settings/providers">Open providers</a>
          </div>

          <div class="stack-list data-list">
            {#each providerScopeCards as card}
              <div class="route-row data-list-row">
                <div class="route-row-header">
                  <strong>{card.title}</strong>
                  <span class="helper-text">{card.providers.length} provider{card.providers.length === 1 ? '' : 's'}</span>
                </div>
                <div class="helper-text">{scopeSummary(card.scope)}</div>
                {#if card.defaultProvider}
                  <div class="helper-text">Default route: <span class="mono">{card.defaultProvider}</span></div>
                {/if}
                {#if card.providers.some((provider) => !provider.has_api_key)}
                  <div class="helper-text" style="color: var(--warning);">Missing keys: {card.providers.filter((provider) => !provider.has_api_key).map((provider) => provider.provider).join(', ')}</div>
                {/if}
              </div>
            {/each}
          </div>
        </section>
      </div>
    </div>
  {/if}
</section>

<style>
  .route-row {
    display: grid;
    gap: 8px;
  }

  .route-row-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
  }

  .embed-cached-models {
    display: flex;
    flex-direction: column;
    gap: 0.5rem;
  }

  .embed-chip-list {
    display: flex;
    flex-wrap: wrap;
    gap: 0.5rem;
  }

  .embed-model-chip {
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

  .embed-model-chip:hover {
    border-color: var(--accent, #2563eb);
  }

  .embed-model-chip.is-active {
    border-color: var(--accent, #2563eb);
    background: color-mix(in srgb, var(--accent, #2563eb) 10%, transparent);
    font-weight: 500;
  }

  @media (min-width: 1025px) { .models-columns { grid-template-columns: minmax(0, 1.6fr) minmax(280px, 1fr); } }
</style>
