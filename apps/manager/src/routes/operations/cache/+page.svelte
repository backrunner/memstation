<svelte:options runes={false} />

<script lang="ts">
  import Button from '#lib/components/ui/Button.svelte';
  import { onMount } from 'svelte';

  import { clearCaches, fetchCacheStatus, flushTokenCaches } from '#lib/api/client.ts';
  import KpiCard from '#lib/components/charts/KpiCard.svelte';
  import JsonView from '#lib/components/content/JsonView.svelte';
  import PageHeader from '#lib/components/layout/PageHeader.svelte';
  import StatusBadge from '#lib/components/ui/StatusBadge.svelte';
  import { selectedTarget, targetState } from '#lib/stores/targets.ts';
  import type { CacheStatusPayload } from '#lib/types.ts';

  let loading = true;
  let mutating = false;
  let error = '';
  let actionMessage = '';
  let lastLoadKey = '';
  let cacheStatus: CacheStatusPayload | null = null;

  onMount(async () => {
    await loadCache();
  });

  $: loadKey = `${$selectedTarget?.id ?? 'none'}:${$targetState.session.authenticated ? 'auth' : 'anon'}`;
  $: if (loadKey !== lastLoadKey && !$targetState.session.checking) {
    lastLoadKey = loadKey;
    void loadCache();
  }

  async function loadCache(): Promise<void> {
    if (!$selectedTarget || !$targetState.session.authenticated) {
      loading = false;
      return;
    }
    loading = true;
    error = '';
    try {
      cacheStatus = await fetchCacheStatus($selectedTarget);
    } catch (cause) {
      error = cause instanceof Error ? cause.message : 'Failed to load cache status';
    } finally {
      loading = false;
    }
  }

  async function handleFlushTokenCaches(): Promise<void> {
    if (!$selectedTarget || mutating) return;
    mutating = true;
    error = '';
    actionMessage = '';
    try {
      const res = await flushTokenCaches($selectedTarget);
      actionMessage = res.flushed
        ? `Persisted ${res.files_written} local tokenization cache snapshot(s) to disk.`
        : 'No local tokenization cache snapshots were written (runtime inactive or cache directory unconfigured).';
      cacheStatus = await fetchCacheStatus($selectedTarget);
    } catch (cause) {
      error = cause instanceof Error ? cause.message : 'Failed to flush token caches';
    } finally {
      mutating = false;
    }
  }

  async function handleClearCaches(): Promise<void> {
    if (!$selectedTarget || mutating) return;
    mutating = true;
    error = '';
    actionMessage = '';
    try {
      const res = await clearCaches($selectedTarget, 'all');
      actionMessage = `Cleared caches (${res.cleared_scopes.join(', ') || 'none'}).`;
      cacheStatus = await fetchCacheStatus($selectedTarget);
    } catch (cause) {
      error = cause instanceof Error ? cause.message : 'Failed to clear caches';
    } finally {
      mutating = false;
    }
  }

  function formatBytes(bytes: number): string {
    if (!Number.isFinite(bytes) || bytes <= 0) return '0 B';
    if (bytes >= 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
    if (bytes >= 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
    if (bytes >= 1024) return `${(bytes / 1024).toFixed(1)} KB`;
    return `${bytes} B`;
  }

  function formatHitRate(hits: number, misses: number): string {
    const total = hits + misses;
    if (total <= 0) return '0.0%';
    return `${((hits / total) * 100).toFixed(1)}%`;
  }

  $: inferenceKv = cacheStatus?.inference_kv ?? null;
  $: rerankCache = cacheStatus?.rerank_score_cache ?? null;
  $: embedCache = cacheStatus?.embedding_cache ?? null;
  $: totalInferenceKvBytes = (inferenceKv?.rerankers ?? []).reduce(
    (sum, item) => sum + item.static_kv_bytes + item.query_kv_bytes + (item.doc_kv?.ram_bytes ?? 0),
    0
  ) + (inferenceKv?.embedding?.static_query_kv_bytes ?? 0);
</script>

<section class="page-stack">
  <PageHeader title="Cache">
    <div slot="actions" class="action-row">
      {#if inferenceKv?.enabled}
        <Button class="btn-secondary btn-sm" type="button" disabled={mutating} onclick={handleFlushTokenCaches}>
          Flush token caches
        </Button>
      {/if}
      <Button class="btn-secondary btn-sm" type="button" disabled={mutating} onclick={handleClearCaches}>
        Clear caches
      </Button>
      <Button class="btn-secondary btn-sm" type="button" disabled={loading} onclick={loadCache}>
        Refresh
      </Button>
    </div>
  </PageHeader>

  {#if actionMessage}
    <div class="notice-card" role="status" aria-live="polite">{actionMessage}</div>
  {/if}

  {#if !$targetState.session.authenticated}
    <div class="notice-card">Connect this target to inspect cache status.</div>
  {:else if error}
    <div class="error-state" role="alert">{error}</div>
  {:else if loading}
    <div class="notice-card">Loading cache status…</div>
  {:else if cacheStatus}
    <div class="kpi-grid summary-metrics">
      <KpiCard
        label="Rerank score cache"
        value={rerankCache ? `${(rerankCache.hit_rate * 100).toFixed(1)}%` : 'N/A'}
        meta={rerankCache ? `${rerankCache.l1_entries.toLocaleString()} / ${rerankCache.l1_capacity.toLocaleString()} L1 · ${rerankCache.l1_hits + rerankCache.l2_hits} hits / ${rerankCache.misses} misses` : 'Unavailable'}
      />
      <KpiCard
        label="Embedding cache"
        value={embedCache ? `${(embedCache.hit_rate * 100).toFixed(1)}%` : 'N/A'}
        meta={embedCache ? `${embedCache.l1_entries.toLocaleString()} / ${embedCache.l1_capacity.toLocaleString()} L1 · ${embedCache.l1_hits + embedCache.l2_hits} hits / ${embedCache.misses} misses` : 'Unavailable'}
      />
      <KpiCard
        label="Inference KV engine"
        value={inferenceKv?.enabled ? (inferenceKv.backend ?? inferenceKv.state) : 'disabled'}
        meta={inferenceKv?.device ? `${inferenceKv.device} · ${inferenceKv.state}` : 'Remote / disabled'}
      />
      <KpiCard
        label="Resident KV memory"
        value={formatBytes(totalInferenceKvBytes)}
        meta={inferenceKv?.enabled ? `${inferenceKv.rerankers.length} reranker(s) · ${inferenceKv.embedding ? '1 embedder' : '0 embedders'}` : 'No local KV resident'}
      />
    </div>

    {#if inferenceKv?.enabled}
      <section class="card is-flush">
        <div class="card-header">
          <div class="page-header-meta">
            <h2 id="resident-rerankers-kv-heading" class="section-title">Local inference KV &amp; token caches</h2>
          </div>
          <StatusBadge
            tone={inferenceKv.state === 'ready' ? 'success' : inferenceKv.state === 'error' ? 'danger' : 'muted'}
            label={inferenceKv.state}
          />
        </div>
        <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
        <div class="table-scroll" tabindex="0" role="region" aria-labelledby="resident-rerankers-kv-heading">
          <table class="data-table">
            <thead>
              <tr>
                <th scope="col">Model</th>
                <th scope="col">Mode / Kernel</th>
                <th scope="col">Static KV</th>
                <th scope="col">Query Prefix KV</th>
                <th scope="col">Token ID Cache</th>
                <th scope="col">Doc-KV (RAM / NVMe)</th>
              </tr>
            </thead>
            <tbody>
              {#each inferenceKv.rerankers as item}
                <tr>
                  <th scope="row" class="mono">{item.model_id}</th>
                  <td>
                    <span class="mono">{item.profile}</span>
                    <div class="subtle-text">{item.kernel}{item.doc_first ? ' · doc-first' : ''}</div>
                  </td>
                  <td class="mono">{formatBytes(item.static_kv_bytes)}</td>
                  <td class="mono">
                    {item.query_kv_entries} ({formatBytes(item.query_kv_bytes)})
                    <div class="subtle-text">Hit {formatHitRate(item.query_kv_hits, item.query_kv_misses)}</div>
                  </td>
                  <td class="mono">
                    {item.token_cache_entries.toLocaleString()} / {item.token_cache_capacity.toLocaleString()}
                    <div class="subtle-text">Hit {formatHitRate(item.token_cache_hits, item.token_cache_misses)}</div>
                  </td>
                  <td class="mono">
                    {#if item.doc_kv}
                      {item.doc_kv.ram_entries} RAM ({formatBytes(item.doc_kv.ram_bytes)}) · {item.doc_kv.disk_entries} disk ({formatBytes(item.doc_kv.disk_bytes)})
                      <div class="subtle-text">Hit {formatHitRate(item.doc_kv.ram_hits + item.doc_kv.disk_hits, item.doc_kv.misses)}</div>
                    {:else}
                      <span class="subtle-text">Query-First</span>
                    {/if}
                  </td>
                </tr>
              {/each}
              {#if inferenceKv.embedding}
                <tr>
                  <th scope="row" class="mono">{inferenceKv.embedding.model_id}</th>
                  <td>
                    <span class="mono">{inferenceKv.embedding.profile}</span>
                    <div class="subtle-text">{inferenceKv.embedding.kernel} · embedding</div>
                  </td>
                  <td class="mono">
                    {#if inferenceKv.embedding.static_query_kv_active}
                      {formatBytes(inferenceKv.embedding.static_query_kv_bytes)} ({inferenceKv.embedding.static_query_prefix_len} tok)
                    {:else}
                      <span class="subtle-text">Inactive</span>
                    {/if}
                  </td>
                  <td class="subtle-text">Static query prefix</td>
                  <td class="mono">
                    {inferenceKv.embedding.token_cache_entries.toLocaleString()} / {inferenceKv.embedding.token_cache_capacity.toLocaleString()}
                    <div class="subtle-text">Hit {formatHitRate(inferenceKv.embedding.token_cache_hits, inferenceKv.embedding.token_cache_misses)}</div>
                  </td>
                  <td class="subtle-text">N/A</td>
                </tr>
              {/if}
              {#if inferenceKv.rerankers.length === 0 && !inferenceKv.embedding}
                <tr>
                  <td colspan="6">
                    <div class="empty-state" style="border: none; padding: 12px 0;">
                      {#if inferenceKv.llama_kv_cache_type}
                        llama-server KV cache active ({inferenceKv.llama_kv_cache_type}, {inferenceKv.llama_cache_ram_mb ?? 0} MB RAM).
                      {:else}
                        No local Metal models loaded yet.
                      {/if}
                    </div>
                  </td>
                </tr>
              {/if}
            </tbody>
          </table>
        </div>
      </section>
    {/if}

    <div class="grid-3">
      <section class="card page-stack">
        <div class="page-header">
          <div class="page-header-meta">
            <h2 class="section-title">L1 cache</h2>
          </div>
          <StatusBadge
            tone={cacheStatus.l1.enabled ? 'success' : 'muted'}
            label={cacheStatus.l1.enabled ? 'Enabled' : 'Disabled'}
          />
        </div>
        <JsonView value={cacheStatus.l1} />
      </section>

      <section class="card page-stack">
        <div class="page-header">
          <div class="page-header-meta">
            <h2 class="section-title">L2 cache</h2>
          </div>
          <StatusBadge
            tone={cacheStatus.l2.enabled ? 'success' : 'warning'}
            label={cacheStatus.l2.backend}
          />
        </div>
        <JsonView value={cacheStatus.l2} />
      </section>

      <section class="card page-stack">
        <div class="page-header">
          <div class="page-header-meta">
            <h2 class="section-title">Cache invalidation</h2>
          </div>
          <StatusBadge
            tone={cacheStatus.pubsub.enabled ? 'brand' : 'muted'}
            label={cacheStatus.pubsub.enabled ? 'Pub/Sub active' : 'No fan-out'}
          />
        </div>
        <JsonView value={cacheStatus.pubsub} />
      </section>
    </div>

    <div class="grid-2">
      <section class="card page-stack">
        <div class="page-header">
          <div class="page-header-meta">
            <h2 class="section-title">Operator notes</h2>
          </div>
        </div>
        <div class="stack-list">
          {#each cacheStatus.notes as note}
            <div class="notice-card">{note}</div>
          {/each}
          {#if cacheStatus.notes.length === 0}
            <div class="empty-state">No operator notes returned.</div>
          {/if}
        </div>
      </section>

      <section class="card page-stack">
        <div class="page-header">
          <div class="page-header-meta">
            <h2 class="section-title">Cache health</h2>
          </div>
          <StatusBadge
            tone={cacheStatus.health?.status === 'ok' ? 'success' : 'warning'}
            label={cacheStatus.health?.status ?? 'unknown'}
          />
        </div>
        <JsonView value={cacheStatus.health?.components ?? {}} />
      </section>
    </div>
  {/if}
</section>

<style>
  .action-row {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
  }
</style>
