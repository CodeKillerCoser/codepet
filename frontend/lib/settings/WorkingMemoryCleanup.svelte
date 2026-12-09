<script lang="ts">
  import { Trash2, X } from "@lucide/svelte";
  import SettingsRow from "../SettingsRow.svelte";
  import * as Dialog from "../ui/dialog/index";
  import { Button } from "../ui/button/index";
  import { clearWorkingMemory, type WorkingMemoryClearResult } from "../taskLedger";

  export let busy = false;
  export let onCleared: (result: WorkingMemoryClearResult) => void = () => {};

  let open = false;
  let notice = "";
  let error = "";
  let trigger: HTMLButtonElement | null = null;

  function openConfirm() {
    if (busy) return;
    error = "";
    open = true;
  }

  function closeConfirm() {
    if (busy) return;
    open = false;
    error = "";
  }

  function formatNotice(result: WorkingMemoryClearResult) {
    const base =
      result.removedTasks > 0 || result.removedRuns > 0
        ? `已清理 ${result.removedTasks} 个任务、${result.removedRuns} 次执行及工作记忆索引。`
        : "工作记忆已清空。";
    return result.externalOwnerActive
      ? `${base} 外部 Agent 进程仍在占用旧索引，重连 Agent 后将自动释放。`
      : base;
  }

  async function confirmClear() {
    if (busy) return;
    busy = true;
    error = "";
    try {
      const result = await clearWorkingMemory();
      notice = formatNotice(result);
      open = false;
      onCleared(result);
    } catch (cause) {
      error = cause instanceof Error ? cause.message : String(cause);
    } finally {
      busy = false;
    }
  }
</script>

<SettingsRow
  label="工作记忆"
  description="清空全部任务、执行记录、知识图谱、召回索引与加工历史；保留模型配置、MCP 凭据与自定义提示词。"
>
  <div class="memory-cleanup-control">
    <Button
      bind:ref={trigger}
      class="danger-action memory-cleanup-danger"
      disabled={busy}
      onclick={openConfirm}
    >
      <Trash2 size={15} aria-hidden="true" />
      {busy ? "清理中…" : "清理工作记忆"}
    </Button>
    {#if notice}
      <span class="memory-cleanup-status" role="status">{notice}</span>
    {/if}
  </div>
</SettingsRow>

<Dialog.Root
  {open}
  onOpenChange={(next) => {
    if (!next && !busy && open) closeConfirm();
  }}
>
  <Dialog.Content
    class="memory-cleanup-dialog pixel-panel"
    showCloseButton={false}
    interactOutsideBehavior="ignore"
    escapeKeydownBehavior={busy ? "ignore" : "close"}
    onCloseAutoFocus={(event) => {
      if (trigger?.isConnected) {
        event.preventDefault();
        trigger.focus({ preventScroll: true });
      }
    }}
  >
    <header class="panel-head">
      <div>
        <Dialog.Title id="memory-cleanup-dialog-title">
          <Trash2 size={18} aria-hidden="true" /> 清理工作记忆
        </Dialog.Title>
      </div>
      <Button
        class="icon-button"
        disabled={busy}
        onclick={closeConfirm}
        aria-label="取消清理工作记忆"
      >
        <X size={17} aria-hidden="true" />
      </Button>
    </header>
    <Dialog.Description id="memory-cleanup-dialog-description">
      此操作不可撤销，将删除本地全部任务与执行记录、知识图谱、召回索引及加工历史。
    </Dialog.Description>
    <p class="memory-cleanup-note">
      模型配置、MCP 凭据、自定义提示词及其他应用设置会保留。
    </p>
    {#if error}
      <p class="error" role="alert">{error}</p>
    {/if}
    <div class="row-actions memory-cleanup-actions">
      <Button disabled={busy} onclick={closeConfirm}>取消</Button>
      <Button class="danger-action memory-cleanup-danger" disabled={busy} onclick={confirmClear}>
        <Trash2 size={15} aria-hidden="true" />
        {busy ? "清理中…" : "确认清理"}
      </Button>
    </div>
  </Dialog.Content>
</Dialog.Root>

<style>
  .memory-cleanup-control {
    display: flex;
    flex-direction: column;
    align-items: flex-end;
    gap: 6px;
    min-width: 0;
  }

  .memory-cleanup-status {
    color: var(--app-muted);
    font-size: var(--font-size-caption);
    line-height: var(--line-height-body);
    text-align: right;
    overflow-wrap: anywhere;
  }

  :global(.cn-dialog-content.memory-cleanup-dialog) {
    width: min(460px, calc(100vw - 24px));
    gap: 12px;
    padding: 20px;
    border: 1px solid var(--app-border);
    border-radius: 12px;
    background: var(--app-surface);
    color: var(--app-text);
  }

  :global(.memory-cleanup-dialog [data-slot="dialog-title"]) {
    display: inline-flex;
    align-items: center;
    gap: 8px;
    margin: 0;
    font: var(--font-section);
    color: var(--app-text);
  }

  :global(.memory-cleanup-dialog [data-slot="dialog-description"]) {
    margin: 0;
    color: var(--app-text);
    font-size: var(--font-size-body);
    line-height: var(--line-height-body-relaxed);
  }

  .memory-cleanup-note {
    margin: 0;
    color: var(--app-muted);
    font-size: var(--font-size-caption);
    line-height: var(--line-height-body);
  }

  .memory-cleanup-actions {
    display: flex;
    justify-content: flex-end;
    gap: 8px;
    margin-top: 4px;
  }

  :global(.memory-cleanup-dialog .memory-cleanup-actions button) {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 6px;
    min-height: 32px;
    padding: 0 12px;
    border: 1px solid var(--app-border);
    border-radius: 8px;
    background: var(--app-surface-soft);
    color: var(--app-text);
    font: inherit;
    font-size: var(--font-size-label);
    font-weight: var(--font-weight-medium);
    cursor: pointer;
  }

  :global(.memory-cleanup-dialog .memory-cleanup-actions button:hover:not(:disabled)) {
    background: var(--color-main-hover);
  }

  :global(.memory-cleanup-dialog .memory-cleanup-actions button:focus-visible) {
    outline: 2px solid var(--color-focus-ring);
    outline-offset: 2px;
  }

  :global(.main-theme button.memory-cleanup-danger),
  :global(.memory-cleanup-dialog button.memory-cleanup-danger) {
    color: var(--color-main-danger-text);
    border-color: color-mix(in srgb, var(--color-main-danger-text) 38%, var(--app-border));
  }

  :global(.main-theme button.memory-cleanup-danger:hover:not(:disabled)),
  :global(.memory-cleanup-dialog button.memory-cleanup-danger:hover:not(:disabled)) {
    background: color-mix(in srgb, var(--color-main-danger-text) 10%, var(--app-surface-soft));
    border-color: color-mix(in srgb, var(--color-main-danger-text) 52%, var(--app-border));
  }
</style>
