const sampleCalls = Array.from({ length: 35 }, (_, index) => {
  const isCodex = index % 2 === 0;
  return {
    id: String(35 - index),
    startedAt: 1796000000000 - index * 7_000,
    durationUs: index === 2 ? null : index === 0 ? 265_000 : 12_500 + index * 1700,
    agent: isCodex ? 'codex' : 'claude',
    caller: isCodex ? 'codex-cli 0.192' : 'Claude Code 2.1.263',
    conversations: isCodex ? ['00000000-0000-4000-8000-000000000001'] : [],
    transport: isCodex ? 'stdio' : 'http',
    tool: ['finish-task-run', 'find-task-runs', 'comment-task-run'][index % 3],
    status: index === 2 ? 'awaiting' : index === 1 ? 'error' : 'success',
    summary: index === 0 ? '核对最新构建和验收内容' : `审计活动样例 ${index + 1}`,
    arguments: { taskId: 'qa-task', ...(index === 0 ? { conclusion: '确认主干构建通过' } : {}) },
    receipt: index === 0 ? { taskId: 'qa-task', revision: 2 } : null,
    error: index === 1 ? '验收项阶段不匹配' : null,
    replyBytes: index === 2 ? null : 349,
  };
});

export function mcpActivityFixture(filter: { before?: number; agent?: string; caller?: string; tool?: string; status?: string; query?: string }, empty: boolean) {
  const calls = empty ? [] : sampleCalls;
  const rows = calls.filter(call =>
    (!filter.before || +call.id < filter.before) &&
    (!filter.agent || call.agent === filter.agent) &&
    (!filter.caller || call.caller === filter.caller) &&
    (!filter.tool || call.tool === filter.tool) &&
    (!filter.status || call.status === filter.status) &&
    (!filter.query || JSON.stringify(call).includes(filter.query))
  );
  return {
    items: rows.slice(0, 30),
    nextBefore: rows.length > 30 ? +rows[29].id : null,
    agents: [...new Set(calls.map(call => call.agent))],
    callers: [...new Set(calls.map(call => call.caller))],
    tools: [...new Set(calls.map(call => call.tool))],
  };
}
