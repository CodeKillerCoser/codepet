// @vitest-environment jsdom
import { afterEach, expect, test, vi } from "vitest";
import { mount, tick, unmount } from "svelte";
import WorkingMemoryCleanup from "./WorkingMemoryCleanup.svelte";
import { clearWorkingMemory, type WorkingMemoryClearResult } from "../taskLedger";

vi.mock("../taskLedger", () => ({ clearWorkingMemory: vi.fn() }));

let component: ReturnType<typeof mount> | undefined;
let root: HTMLDivElement | undefined;
const mountInTheme = (props: Record<string, unknown> = {}) => {
  root = document.createElement("div");
  root.className = "main-theme";
  document.body.append(root);
  component = mount(WorkingMemoryCleanup, { target: root, props });
};
const settle = async () => {
  for (let i = 0; i < 6; i++) {
    await Promise.resolve();
    await tick();
  }
};

afterEach(async () => {
  if (component) await unmount(component);
  component = undefined;
  root?.remove();
  root = undefined;
  vi.resetAllMocks();
});

test("cancelling confirmation does not clear working memory", async () => {
  const onCleared = vi.fn();
  mountInTheme({ onCleared });
  await settle();

  const openButton = [...document.querySelectorAll("button")].find((b) =>
    b.textContent?.includes("清理工作记忆"),
  )!;
  openButton.click();
  await settle();

  expect(document.body.textContent).toContain("此操作不可撤销");
  const cancelButton = [...document.querySelectorAll("button")].find(
    (b) => b.textContent?.trim() === "取消",
  )!;
  cancelButton.click();
  await settle();

  expect(clearWorkingMemory).not.toHaveBeenCalled();
  expect(onCleared).not.toHaveBeenCalled();
});

test("confirms cleanup once, prevents duplicate submit, and reports counts", async () => {
  let resolve!: (value: WorkingMemoryClearResult) => void;
  vi.mocked(clearWorkingMemory).mockImplementationOnce(
    () =>
      new Promise((done) => {
        resolve = done;
      }),
  );
  const onCleared = vi.fn();
  mountInTheme({ onCleared });
  await settle();

  [...document.querySelectorAll("button")]
    .find((b) => b.textContent?.includes("清理工作记忆"))!
    .click();
  await settle();

  const confirmButton = [...document.querySelectorAll("button")].find((b) =>
    b.textContent?.includes("确认清理"),
  )!;
  confirmButton.click();
  await settle();
  expect(confirmButton.disabled).toBe(true);
  confirmButton.click();
  expect(clearWorkingMemory).toHaveBeenCalledTimes(1);

  resolve({
    removedTasks: 4,
    removedRuns: 7,
    recallCleared: true,
    externalOwnerActive: false,
  });
  await settle();

  expect(onCleared).toHaveBeenCalledWith({
    removedTasks: 4,
    removedRuns: 7,
    recallCleared: true,
    externalOwnerActive: false,
  });
  expect(document.querySelector('[role="status"]')?.textContent).toContain(
    "已清理 4 个任务、7 次执行及工作记忆索引。",
  );
});

test("keeps dialog open with alert on failure and notes external agent lock when present", async () => {
  vi.mocked(clearWorkingMemory)
    .mockRejectedValueOnce(new Error("Task lineage is busy in another operation"))
    .mockResolvedValueOnce({
      removedTasks: 0,
      removedRuns: 0,
      recallCleared: false,
      externalOwnerActive: true,
    });
  mountInTheme();
  await settle();

  [...document.querySelectorAll("button")]
    .find((b) => b.textContent?.includes("清理工作记忆"))!
    .click();
  await settle();

  [...document.querySelectorAll("button")]
    .find((b) => b.textContent?.includes("确认清理"))!
    .click();
  await settle();

  expect(document.querySelector('[role="alert"]')?.textContent).toContain(
    "Task lineage is busy",
  );

  [...document.querySelectorAll("button")]
    .find((b) => b.textContent?.includes("确认清理"))!
    .click();
  await settle();

  expect(document.querySelector('[role="status"]')?.textContent).toContain(
    "外部 Agent 进程仍在占用旧索引",
  );
});
