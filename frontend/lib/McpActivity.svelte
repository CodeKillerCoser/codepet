<script lang="ts">
  import { onMount, onDestroy } from 'svelte';
  import { ChevronLeft, ChevronRight, RefreshCw, Search } from '@lucide/svelte';
  import { Button } from './ui/button/index';
  import AppSidePanel from './shell/AppSidePanel.svelte';
  import { actorLabel, taskRequest } from './taskLedger';

  type CallStatus = 'awaiting' | 'success' | 'error' | 'deferred';
  interface Call {
    id: string;
    startedAt: number;
    durationUs: number | null;
    agent: string;
    caller: string | null;
    conversations: string[];
    transport: 'stdio' | 'http';
    tool: string;
    status: CallStatus;
    summary: string;
    arguments: Record<string, unknown>;
    receipt: Record<string, unknown> | null;
    error: string | null;
    replyBytes: number | null;
  }
  interface Page { items: Call[]; nextBefore: number | null; agents: string[]; callers: string[]; tools: string[] }
  const statuses: Record<CallStatus, string> = { awaiting: '未回执', success: '成功', error: '失败', deferred: '已受理' };
  const agentName = (agent: string) => agent === 'unknown' ? '未知 Agent' : actorLabel(agent);
  const timestamp = (value: number) => fullDate.format(value);
  const fullDate = new Intl.DateTimeFormat('zh-CN', {
    month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit', second: '2-digit', hour12: false,
  });
  const milliseconds = (value: number | null) => value === null ? '—' : `${(value / 1000).toLocaleString('zh-CN', { maximumFractionDigits: 2 })} ms`;
  const slowLimit = 200_000;

  let page: Page = { items: [], nextBefore: null, agents: [], callers: [], tools: [] };
  let cursors: (number | null)[] = [null];
  let loading = true, error = '', query = '', appliedQuery = '', agent = '', caller = '', tool = '', status = '';
  let selected: Call | null = null, trigger: HTMLButtonElement | undefined;
  let generation = 0;

  $: durations = page.items.flatMap(call => call.durationUs === null ? [] : [call.durationUs]).sort((a, b) => a - b);
  $: p95 = durations[Math.ceil(durations.length * 0.95) - 1] ?? null;
  $: slowCount = durations.filter(value => value > slowLimit).length;
  $: failedCount = page.items.filter(call => call.status === 'error').length;

  async function load(nextCursors = cursors) {
    const request = ++generation;
    loading = true;
    error = '';
    try {
      const next = await taskRequest<Page>('mcp-activity', {
        filter: { agent: agent || undefined, caller: caller || undefined, tool: tool || undefined, status: status || undefined,
          query: appliedQuery || undefined, before: nextCursors.at(-1) ?? undefined },
      });
      if (request !== generation) return;
      page = next;
      cursors = nextCursors;
    } catch (reason) {
      if (request === generation) error = String(reason);
    } finally {
      if (request === generation) loading = false;
    }
  }
  function applyFilters() {
    appliedQuery = query.trim();
    void load([null]);
  }

  onMount(() => { void load(); });
  onDestroy(() => { ++generation; });
</script>

<section class="workbench mcp-activity" aria-label="MCP 活动中心" tabindex="-1">
  <header class="activity-heading">
    <div>
      <h2>MCP 调用</h2>
      <p>Code Pet 任务 MCP · 耗时由服务端记录</p>
    </div>
    <Button variant="outline" disabled={loading} onclick={() => void load([null])}><RefreshCw size={15} />刷新</Button>
  </header>

  <dl class="metrics" aria-label="本页统计">
    <div><dt>本页 P95</dt><dd>{milliseconds(p95)}</dd></div>
    <div><dt>超过 200 ms</dt><dd>{slowCount}</dd></div>
    <div><dt>失败</dt><dd>{failedCount}</dd></div>
  </dl>

  <form class="filters" onsubmit={(event) => { event.preventDefault(); applyFilters(); }}>
    <label class="search">
      <Search size={15} aria-hidden="true" />
      <input type="search" aria-label="搜索 MCP 调用" placeholder="搜索操作、内容或任务 ID" bind:value={query} />
    </label>
    <Button type="submit" variant="outline">搜索</Button>
    <select aria-label="按 Agent 筛选" value={agent} onchange={(event) => { agent = event.currentTarget.value; applyFilters(); }}>
      <option value="">全部 Agent</option>
      {#each page.agents as value}<option {value}>{agentName(value)}</option>{/each}
    </select>
    <select aria-label="按调用方筛选" value={caller} onchange={(event) => { caller = event.currentTarget.value; applyFilters(); }}>
      <option value="">全部调用方</option>
      {#each page.callers as value}<option {value}>{value}</option>{/each}
    </select>
    <select aria-label="按方法筛选" value={tool} onchange={(event) => { tool = event.currentTarget.value; applyFilters(); }}>
      <option value="">全部方法</option>
      {#each page.tools as value}<option {value}>{value}</option>{/each}
    </select>
    <select aria-label="按结果筛选" value={status} onchange={(event) => { status = event.currentTarget.value; applyFilters(); }}>
      <option value="">全部结果</option>
      {#each Object.entries(statuses) as [value, label]}<option {value}>{label}</option>{/each}
    </select>
  </form>

  {#if error}<div class="audit-error" role="alert">{error}</div>{/if}
  {#if loading && page.items.length === 0}
    <p class="empty" role="status">正在读取活动…</p>
  {:else if page.items.length === 0 && !error}
    <p class="empty" role="status">{agent || caller || tool || status || appliedQuery ? '没有符合条件的调用' : '新版 MCP 接收到调用后，记录会出现在这里。'}</p>
  {:else if page.items.length > 0}
    <nav class="pagination" aria-label="调用记录分页">
      <Button variant="outline" disabled={loading || cursors.length === 1} onclick={() => void load(cursors.slice(0, -1))}><ChevronLeft size={16} />上一页</Button>
      <span>第 {cursors.length} 页 · {page.items.length} 项</span>
      <Button variant="outline" disabled={loading || page.nextBefore === null} onclick={() => void load([...cursors, page.nextBefore])}>下一页<ChevronRight size={16} /></Button>
    </nav>
    <div class="audit-list" aria-busy={loading}>
      <div class="record head" aria-hidden="true"><span>时间</span><span>Agent / 调用方</span><span>操作与内容</span><span>结果</span><span>耗时</span></div>
      {#each page.items as call (call.id)}
        <button class="record audit-row" type="button" onclick={(event) => { trigger = event.currentTarget; selected = call; }}>
          <time datetime={new Date(call.startedAt).toISOString()}>{timestamp(call.startedAt)}</time>
          <span class="who"><strong>{agentName(call.agent)}</strong><small title={call.caller ?? undefined}>{call.caller ?? '调用方未知'}</small></span>
          <span class="operation"><strong>{call.tool}</strong>{#if call.summary}<small>{call.summary}</small>{/if}</span>
          <span class="result" class:bad={call.status === 'error'} class:ok={call.status === 'success'}>{statuses[call.status]}</span>
          <span class="duration" class:bad={(call.durationUs ?? 0) > slowLimit}>{milliseconds(call.durationUs)}</span>
        </button>
      {/each}
    </div>

  {/if}
</section>

<AppSidePanel open={selected !== null} title={selected?.tool ?? '调用详情'} description="MCP 调用详情" closeLabel="关闭调用详情" returnFocus={trigger} onClose={() => selected = null}>
  {#if selected}
    <div class="audit-detail">
      <dl class="facts">
        <div><dt>开始时间</dt><dd>{timestamp(selected.startedAt)}</dd></div>
        <div><dt>Agent</dt><dd>{agentName(selected.agent)}</dd></div>
        <div><dt>调用方</dt><dd>{selected.caller ?? '未知'}</dd></div>
        <div><dt>连接</dt><dd>{selected.transport.toUpperCase()}</dd></div>
        <div><dt>结果</dt><dd>{statuses[selected.status]}</dd></div>
        <div><dt>服务端耗时</dt><dd>{milliseconds(selected.durationUs)}</dd></div>
        <div><dt>回包正文</dt><dd>{selected.replyBytes === null ? '—' : `${selected.replyBytes.toLocaleString('zh-CN')} B`}</dd></div>
      </dl>
      {#if selected.conversations.length}<section><h3>关联对话</h3><ul>{#each selected.conversations as id}<li>{id}</li>{/each}</ul></section>{/if}
      {#if selected.error}<section><h3>错误</h3><p class="audit-error">{selected.error}</p></section>{/if}
      {#if Object.keys(selected.arguments).length}<section><h3>请求摘要</h3><pre>{JSON.stringify(selected.arguments, null, 2)}</pre></section>{/if}
      {#if selected.receipt && Object.keys(selected.receipt).length}<section><h3>回执</h3><pre>{JSON.stringify(selected.receipt, null, 2)}</pre></section>{/if}
    </div>
  {/if}
</AppSidePanel>

<style>
  .mcp-activity { min-width: 0; width: 100%; color: var(--app-text); outline: none; }
  .activity-heading { display: flex; justify-content: space-between; align-items: center; gap: 12px; }
  h2 { margin: 0; font: var(--font-title); }
  .activity-heading p, .pagination span, small, time, dt, .empty { color: var(--app-muted); font: var(--font-caption); }
  .activity-heading p { margin: 4px 0 0; }
  .metrics { display: grid; grid-template-columns: repeat(3, minmax(0, 1fr)); gap: 8px; margin: 14px 0; }
  .metrics div { padding: 9px 10px; min-width: 0; border: 1px solid var(--app-border); border-radius: 8px; background: var(--app-surface-soft); }
  dd { margin: 3px 0 0; overflow-wrap: anywhere; }
  .metrics dd { font: var(--font-label); font-variant-numeric: tabular-nums; }
  .filters { display: flex; flex-wrap: wrap; align-items: stretch; gap: 6px; margin-bottom: 12px; }
  .search { flex: 1 1 210px; min-width: 0; display: flex; align-items: center; gap: 6px; padding: 0 8px; color: var(--app-muted); }
  .search, select { border: 1px solid var(--app-border); border-radius: 6px; background: var(--app-surface); min-height: 32px; }
  .search:focus-within, select:focus-visible { outline: 2px solid var(--app-accent); outline-offset: 1px; }
  .search input[type="search"] { min-width: 0; flex: 1; padding: 0; border: 0; background: transparent; outline: none; box-shadow: none; color: var(--app-text); font: var(--font-body); }
  select { color: var(--app-text); font: var(--font-caption); max-width: 100%; }
  .record { display: grid; grid-template-columns: minmax(83px, .85fr) minmax(128px, 1.15fr) minmax(96px, 2fr) minmax(44px, .5fr) minmax(64px, .6fr); gap: 9px; align-items: center; padding: 9px 8px; min-width: 0; width: 100%; text-align: left; }
  .head { font: var(--font-caption); color: var(--app-muted); border-bottom: 1px solid var(--app-border); }
  .audit-row { background: transparent; border: 0; border-bottom: 1px solid var(--app-border); color: var(--app-text); cursor: pointer; }
  .audit-row:hover { background: var(--app-surface-soft); }
  .audit-row:focus-visible { outline: 2px solid var(--app-accent); outline-offset: -2px; }
  .audit-row strong, small { display: block; min-width: 0; overflow: hidden; white-space: nowrap; text-overflow: ellipsis; }
  .audit-row strong { font: var(--font-label); }
  .who small { overflow-wrap: anywhere; white-space: normal; }
  .result, .duration { font: var(--font-caption); font-variant-numeric: tabular-nums; }
  .duration { text-align: right; }
  .bad, .audit-error { color: var(--app-danger); }
  .ok { color: var(--color-success); }
  .empty, .audit-error { margin: 0; padding: 14px 8px; overflow-wrap: anywhere; }
  .pagination { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: 6px; padding-bottom: 8px; }
  .audit-detail { display: grid; gap: 14px; min-width: 0; }
  .facts { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 12px; margin: 0; }
  h3 { margin: 0 0 6px; font: var(--font-label); }
  ul { margin: 0; padding-left: 20px; overflow-wrap: anywhere; }
  pre { white-space: pre-wrap; overflow-wrap: anywhere; margin: 0; padding: 9px; background: var(--app-surface-soft); border: 1px solid var(--app-border); border-radius: 6px; font: var(--font-caption); }
  @media (max-width: 640px) {
    .head { display: none; }
    .record { grid-template-columns: minmax(0,1fr) auto auto; row-gap: 5px; }
    .operation { grid-column: 1 / -1; grid-row: 1; }
    .who, .result, .duration { grid-row: 2; }

    time { grid-column: 1 / -1; }
  }
</style>
