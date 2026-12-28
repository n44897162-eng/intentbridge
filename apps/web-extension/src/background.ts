/**
 * MV3 service worker: owns the WASM engine, drives the active tab through the
 * content script, and keeps flow/runtime state in local browser storage.
 * No page content or screenshot leaves the device.
 */
import type { Flow, Target } from '@intentbridge/action-ir';
import { WasmEngine } from '@intentbridge/engine-wasm';
import { isOrphanedSession, reconciledStatus } from './lifecycle.js';
import {
  buildFlowFromRecording,
  dhashFromRgba,
  runFlow,
  type ActionRequest,
  type BrowserDriver,
  type DriverActResult,
  type DriverFacts,
  type RecorderEvent,
  type SnapshotResult,
} from '@intentbridge/web-core';

interface StoredFlow {
  flow: Flow;
  updated_at: string;
}

interface RuntimeState {
  status: 'idle' | 'recording' | 'running' | 'paused' | 'finished' | 'failed';
  flow_id?: string;
  run_id?: string;
  state?: string;
  error?: { code?: string; message?: string } | null;
  pending?: { kind: string; payload: unknown } | null;
  events?: number;
  action_log?: unknown[];
  visuals_enriched?: number;
  visuals_attempts?: number;
  visuals_error?: string;
  evidence_count?: number;
  summary?: { status: string; state: string };
  updated_at: string;
}

const STORAGE_FLOWS = 'flows';
const STORAGE_RUNTIME = 'runtime';
const STORAGE_RECORDER = 'recorder';
const EVIDENCE_RETENTION_DAYS = 7;
const EVIDENCE_MAX_ITEMS = 50;
const EVIDENCE_MAX_BYTES = 20 * 1024 * 1024;

interface RecorderStoreState {
  tabId: number;
  active: boolean;
  events: RecorderEvent[];
  warnings: string[];
  started_at_wall: number;
}

interface EvidenceRegions {
  target: { x: number; y: number; w: number; h: number } | null;
  sensitive: Array<{ x: number; y: number; w: number; h: number }>;
  mask: Array<{ x: number; y: number; w: number; h: number }>;
  viewport: { w: number; h: number };
}

let runtime: RuntimeState = { status: 'idle', updated_at: new Date().toISOString() };
let runtimeLoaded = false;
let recording: { tabId: number; initialTestIds: string[] } | null = null;
let recorderState: RecorderStoreState | null = null;
let activeRun: {
  cancelled: boolean;
  waiters: Map<string, (value: unknown) => void>;
} | null = null;
let currentTabId: number | null = null;
let lastEventPersist = 0;
let decisionTimedOut = false;
const DECISION_ALARM = 'ib-decision-timeout';
const HEARTBEAT_ALARM = 'ib-run-heartbeat';

let runtimeQueue: Promise<void> = Promise.resolve();
let recorderQueue: Promise<void> = Promise.resolve();

function enqueueRecorder<T>(task: () => Promise<T>): Promise<T> {
  const next = recorderQueue.catch(() => undefined).then(task);
  recorderQueue = next.then(
    () => undefined,
    () => undefined,
  );
  return next;
}

async function saveRuntime(patch: Partial<RuntimeState>): Promise<void> {
  runtimeLoaded = true;
  runtime = { ...runtime, ...patch, updated_at: new Date().toISOString() };
  const snapshot = { ...runtime };
  // Serialise storage writes so a late event update cannot overwrite a newer
  // pending/status transition (the popup would otherwise lose its buttons).
  runtimeQueue = runtimeQueue
    .catch(() => undefined)
    .then(() => chrome.storage.local.set({ [STORAGE_RUNTIME]: snapshot }));
  await runtimeQueue;
}

async function getRuntime(): Promise<RuntimeState> {
  await runtimeQueue.catch(() => undefined);
  if (runtimeLoaded) return runtime;
  const stored = await chrome.storage.local.get(STORAGE_RUNTIME);
  const value = stored[STORAGE_RUNTIME] as RuntimeState | undefined;
  if (value) runtime = value;
  runtimeLoaded = true;
  return runtime;
}

async function saveRecorderState(state: RecorderStoreState | null): Promise<void> {
  recorderState = state;
  if (state) await chrome.storage.session.set({ [STORAGE_RECORDER]: state });
  else await chrome.storage.session.remove(STORAGE_RECORDER);
}

async function loadRecorderState(): Promise<RecorderStoreState | null> {
  if (recorderState) return recorderState;
  const stored = await chrome.storage.session.get(STORAGE_RECORDER);
  const value = stored[STORAGE_RECORDER] as RecorderStoreState | undefined;
  if (value && typeof value === 'object') recorderState = value;
  return recorderState;
}

function isValidRecorderEvent(value: unknown): value is RecorderEvent {
  if (!value || typeof value !== 'object') return false;
  const event = value as Record<string, unknown>;
  if (!['click', 'input', 'select'].includes(String(event.type))) return false;
  const candidate = event.candidate as { candidate_id?: unknown } | undefined;
  if (!candidate || typeof candidate !== 'object' || typeof candidate.candidate_id !== 'string') {
    return false;
  }
  if (typeof event.url !== 'string' || typeof event.taken_at !== 'number') return false;
  if (typeof event.password !== 'boolean') return false;
  return true;
}

async function handleRecorderStateMessage(
  message: Record<string, unknown>,
  sender: chrome.runtime.MessageSender,
): Promise<unknown> {
  const op = String(message['op'] ?? '');
  const tabId = sender.tab?.id;
  if (op === 'load') {
    const state = await loadRecorderState();
    if (!state || !state.active) return { ok: true, recording: null };
    if (tabId !== undefined && state.tabId !== tabId) return { ok: true, recording: null };
    return { ok: true, recording: state };
  }
  if (op === 'save') {
    const state = message['state'] as Partial<RecorderStoreState> | undefined;
    if (!state || !Array.isArray(state.events)) {
      return { ok: false, error: 'invalid recorder state' };
    }
    const current = await loadRecorderState();
    if (!current || !current.active) return { ok: false, error: 'no active recording' };
    if (tabId !== undefined && current.tabId !== tabId) {
      return { ok: false, error: 'recorder tab mismatch' };
    }
    const events = state.events.filter(isValidRecorderEvent).slice(0, 200);
    const warnings = Array.isArray(state.warnings)
      ? state.warnings.filter((item): item is string => typeof item === 'string').slice(0, 50)
      : current.warnings;
    await saveRecorderState({
      tabId: current.tabId,
      active: state.active !== false,
      events,
      warnings,
      started_at_wall:
        typeof state.started_at_wall === 'number' ? state.started_at_wall : current.started_at_wall,
    });
    return { ok: true };
  }
  if (op === 'reset') {
    const current = await loadRecorderState();
    if (current && (tabId === undefined || current.tabId === tabId)) {
      await saveRecorderState({
        ...current,
        active: true,
        events: [],
        warnings: [],
        started_at_wall: Date.now(),
      });
    }
    return { ok: true };
  }
  if (op === 'clear') {
    await saveRecorderState(null);
    return { ok: true };
  }
  return { ok: false, error: 'unknown recorder op' };
}

function effectiveEvidencePolicy(
  flow: Flow,
  step: Flow['steps'][number] | undefined,
): {
  capture: 'none' | 'target' | 'viewport';
  retention_days: number;
  mask_selectors: string[];
  mask_text: boolean;
} {
  const defaults = flow.defaults?.evidence_policy;
  const stepPolicy = step?.evidence_policy;
  return {
    capture: stepPolicy?.capture ?? defaults?.capture ?? 'target',
    retention_days:
      stepPolicy?.retention_days ?? defaults?.retention_days ?? EVIDENCE_RETENTION_DAYS,
    mask_selectors: stepPolicy?.mask_selectors ?? defaults?.mask_selectors ?? [],
    mask_text: stepPolicy?.mask_text ?? defaults?.mask_text ?? true,
  };
}

async function cleanupEvidenceStorage(): Promise<void> {
  const all = await chrome.storage.local.get(null);
  const entries: Array<{ key: string; created_at: number; bytes: number }> = [];
  const removeKeys: string[] = [];
  const now = Date.now();
  for (const [key, value] of Object.entries(all)) {
    if (!key.startsWith('evidence:')) continue;
    const record = value as { png?: unknown; created_at?: unknown; expires_at?: unknown } | null;
    const png = typeof record?.png === 'string' ? record.png : '';
    const created = Date.parse(String(record?.created_at ?? '')) || 0;
    const expires =
      Date.parse(String(record?.expires_at ?? '')) ||
      (created ? created + EVIDENCE_RETENTION_DAYS * 24 * 60 * 60 * 1000 : 0);
    if (!png || !expires || expires <= now) {
      removeKeys.push(key);
      continue;
    }
    entries.push({ key, created_at: created, bytes: png.length });
  }
  entries.sort((a, b) => a.created_at - b.created_at);
  let totalBytes = entries.reduce((sum, item) => sum + item.bytes, 0);
  while (entries.length > EVIDENCE_MAX_ITEMS || totalBytes > EVIDENCE_MAX_BYTES) {
    const oldest = entries.shift();
    if (!oldest) break;
    totalBytes -= oldest.bytes;
    removeKeys.push(oldest.key);
  }
  if (removeKeys.length > 0) await chrome.storage.local.remove(removeKeys);
}

async function getFlows(): Promise<Record<string, StoredFlow>> {
  const stored = await chrome.storage.local.get(STORAGE_FLOWS);
  return (stored[STORAGE_FLOWS] as Record<string, StoredFlow> | undefined) ?? {};
}

async function saveFlow(flow: Flow): Promise<void> {
  const flows = await getFlows();
  flows[flow.flow_id] = { flow, updated_at: new Date().toISOString() };
  await chrome.storage.local.set({ [STORAGE_FLOWS]: flows });
}

async function deleteFlow(flowId: string): Promise<void> {
  const flows = await getFlows();
  delete flows[flowId];
  await chrome.storage.local.set({ [STORAGE_FLOWS]: flows });
}

async function ensureInjected(tabId: number): Promise<void> {
  try {
    const pong = (await chrome.tabs.sendMessage(tabId, { type: 'ib:ping' })) as
      { ok?: boolean } | undefined;
    if (pong?.ok) return;
  } catch {
    /* not injected yet */
  }
  await chrome.scripting.executeScript({ target: { tabId }, files: ['content.js'] });
  for (let attempt = 0; attempt < 20; attempt += 1) {
    try {
      const pong = (await chrome.tabs.sendMessage(tabId, { type: 'ib:ping' })) as
        { ok?: boolean } | undefined;
      if (pong?.ok) return;
    } catch {
      /* retry */
    }
    await new Promise((resolve) => setTimeout(resolve, 80));
  }
  throw new Error('content script did not respond');
}

async function tabMessage<T>(tabId: number, message: Record<string, unknown>): Promise<T> {
  await ensureInjected(tabId);
  const reply = (await chrome.tabs.sendMessage(tabId, message)) as
    | {
        ok?: boolean;
        error?: string;
        snapshot?: T;
        facts?: T;
        recording?: T;
        result?: T;
        regions?: T;
      }
    | undefined;
  if (!reply) throw new Error('empty content-script response');
  if (reply.ok === false) throw new Error(reply.error ?? 'content-script failure');
  return (reply.snapshot ?? reply.facts ?? reply.recording ?? reply.result ?? reply.regions) as T;
}

function waitForNavigation(tabId: number, expectedUrl: string, timeoutMs = 20_000): Promise<void> {
  const normalize = (value: string): string => value.replace(/#.*$/, '').replace(/\/$/, '');
  const expected = normalize(expectedUrl);
  return new Promise((resolve, reject) => {
    const cleanup = (): void => {
      clearTimeout(timer);
      chrome.tabs.onUpdated.removeListener(listener);
    };
    const timer = setTimeout(() => {
      cleanup();
      reject(new Error('tab did not finish loading the requested url'));
    }, timeoutMs);
    const listener = (
      updatedTabId: number,
      change: chrome.tabs.TabChangeInfo,
      tab: chrome.tabs.Tab,
    ): void => {
      if (updatedTabId !== tabId || change.status !== 'complete') return;
      if (normalize(tab.url ?? '') !== expected) return;
      cleanup();
      resolve();
    };
    chrome.tabs.onUpdated.addListener(listener);
  });
}

class ExtensionDriver implements BrowserDriver {
  private readonly tabId: number;
  private readonly appScope: string;
  private readonly startedAt = performance.now();
  lastSnapshot: SnapshotResult | null = null;

  constructor(tabId: number, appScope: string) {
    this.tabId = tabId;
    this.appScope = appScope;
  }

  now(): number {
    return performance.now() - this.startedAt;
  }

  wallTime(): number {
    return Date.now();
  }

  async snapshot(): Promise<SnapshotResult> {
    const snapshot = await tabMessage<SnapshotResult>(this.tabId, { type: 'ib:snapshot' });
    if (!snapshot) throw new Error('no snapshot');
    this.lastSnapshot = snapshot;
    return snapshot;
  }

  async enrichVisuals(snapshot: SnapshotResult, target: Target | null): Promise<void> {
    if (!target?.anchors.visual?.dhash) return;
    runtime.visuals_attempts = (runtime.visuals_attempts ?? 0) + 1;
    await saveRuntime({ visuals_attempts: runtime.visuals_attempts });
    try {
      const tab = await chrome.tabs.get(this.tabId);
      await chrome.tabs.update(this.tabId, { active: true });
      await new Promise((resolve) => setTimeout(resolve, 120));
      const dataUrl = await chrome.tabs.captureVisibleTab(tab.windowId, { format: 'png' });
      const base64 = dataUrl.slice(dataUrl.indexOf(',') + 1);
      const bytes = Uint8Array.from(atob(base64), (character) => character.charCodeAt(0));
      const bitmap = await createImageBitmap(new Blob([bytes], { type: 'image/png' }));
      const canvas = new OffscreenCanvas(bitmap.width, bitmap.height);
      const context = canvas.getContext('2d');
      if (!context) return;
      context.drawImage(bitmap, 0, 0);
      const scaleX = bitmap.width / Math.max(1, snapshot.viewport.w);
      const scaleY = bitmap.height / Math.max(1, snapshot.viewport.h);
      for (const candidate of snapshot.candidates) {
        const rect = candidate.rect;
        if (!rect || rect.w < 2 || rect.h < 2) continue;
        const x = Math.max(0, Math.min(bitmap.width - 1, Math.round(rect.x * scaleX)));
        const y = Math.max(0, Math.min(bitmap.height - 1, Math.round(rect.y * scaleY)));
        const w = Math.max(1, Math.min(bitmap.width - x, Math.round(rect.w * scaleX)));
        const h = Math.max(1, Math.min(bitmap.height - y, Math.round(rect.h * scaleY)));
        try {
          const pixels = context.getImageData(x, y, w, h).data;
          candidate.visual = { ...(candidate.visual ?? {}), dhash: dhashFromRgba(pixels, w, h) };
        } catch {
          /* malformed crop */
        }
      }
      runtime.visuals_enriched = (runtime.visuals_enriched ?? 0) + 1;
      await saveRuntime({ visuals_enriched: runtime.visuals_enriched });
    } catch (error) {
      runtime.visuals_error = String((error as Error).message ?? error);
      await saveRuntime({ visuals_error: runtime.visuals_error });
    }
  }

  async facts(): Promise<DriverFacts> {
    const facts = await tabMessage<DriverFacts>(this.tabId, { type: 'ib:facts' });
    if (!facts) throw new Error('no facts');
    return facts;
  }

  async act(request: ActionRequest): Promise<DriverActResult> {
    if (request.action === 'launch') {
      const url = String(request.params['url'] ?? '');
      if (!url) return { error: { code: 'INVALID_IR', message: 'launch url missing' } };
      let parsed: URL;
      try {
        parsed = new URL(url);
      } catch {
        return { error: { code: 'INVALID_IR', message: 'launch url invalid' } };
      }
      const expected = this.appScope.trim().replace(/\/+$/, '').toLowerCase();
      if (parsed.origin.toLowerCase() !== expected) {
        return {
          error: {
            code: 'UNSAFE_FLOW',
            message: 'launch URL origin does not match the flow app scope',
          },
        };
      }
      if (request.params['app_id'] !== undefined) {
        const appId = String(request.params['app_id']).trim().replace(/\/+$/, '').toLowerCase();
        if (appId !== expected) {
          return {
            error: {
              code: 'UNSAFE_FLOW',
              message: 'launch app_id does not match the flow app scope',
            },
          };
        }
      }
      const loaded = waitForNavigation(this.tabId, url);
      await chrome.tabs.update(this.tabId, { url });
      await loaded;
      await ensureInjected(this.tabId);
      return {};
    }
    if (request.action === 'activate') {
      await chrome.tabs.update(this.tabId, { active: true });
      return {};
    }
    const result = await tabMessage<DriverActResult>(this.tabId, { type: 'ib:act', request });
    return result ?? {};
  }

  async sleep(ms: number): Promise<void> {
    await new Promise((resolve) => setTimeout(resolve, ms));
  }

  async secret(alias: string): Promise<string> {
    const key = `secret:${alias}`;
    const stored = await chrome.storage.session.get(key);
    const value = stored[key];
    if (typeof value !== 'string') throw new Error(`SECRET_NOT_FOUND: ${alias}`);
    return value;
  }
}

function requestDecision(kind: string, payload: unknown): Promise<unknown> {
  if (!activeRun) return Promise.resolve(null);
  void chrome.alarms.create(DECISION_ALARM, { delayInMinutes: 10 });
  return new Promise((resolve) => {
    activeRun?.waiters.set(kind, resolve);
    void saveRuntime({ status: 'paused', pending: { kind, payload } });
  });
}

function resolveDecision(kind: string, value: unknown): boolean {
  const waiter = activeRun?.waiters.get(kind);
  if (!waiter) return false;
  activeRun?.waiters.delete(kind);
  void chrome.alarms.clear(DECISION_ALARM);
  void saveRuntime({ status: 'running', pending: null });
  waiter(value);
  return true;
}

let compiledModule: Promise<WebAssembly.Module> | null = null;

async function createEngine(): Promise<WasmEngine> {
  if (!compiledModule) {
    compiledModule = (async () => {
      const bytes = await (await fetch(chrome.runtime.getURL('ib_runtime.wasm'))).arrayBuffer();
      return WebAssembly.compile(bytes);
    })();
  }
  return WasmEngine.fromModule(await compiledModule);
}

async function validateWithEngine(flow: Flow): Promise<void> {
  const engine = await createEngine();
  try {
    const loaded = engine.load(flow);
    if (!loaded.ok) {
      throw new Error(
        `flow validation failed: ${JSON.stringify(loaded.error?.detail ?? loaded.error)}`,
      );
    }
    const validated = engine.validate();
    if (!validated.ok) {
      throw new Error(
        `flow is not runnable: ${JSON.stringify(validated.error?.detail ?? validated.error)}`,
      );
    }
  } finally {
    engine.dispose();
  }
}

async function captureApprovalEvidence(
  tabId: number,
  runId: string,
  stepId: string,
  policy: {
    capture: 'none' | 'target' | 'viewport';
    retention_days: number;
    mask_selectors: string[];
    mask_text: boolean;
  },
  candidateId?: string,
): Promise<void> {
  const tab = await chrome.tabs.get(tabId);
  await chrome.tabs.update(tabId, { active: true });
  await new Promise((resolve) => setTimeout(resolve, 120));
  const regions = await tabMessage<EvidenceRegions>(tabId, {
    type: 'ib:evidence-regions',
    candidateId: candidateId ?? null,
    maskSelectors: policy.mask_selectors,
    maskText: policy.mask_text,
  });
  if (
    !regions ||
    typeof regions !== 'object' ||
    !regions.viewport ||
    !Array.isArray(regions.sensitive) ||
    !Array.isArray(regions.mask)
  ) {
    throw new Error('evidence regions are unavailable');
  }
  const dataUrl = await chrome.tabs.captureVisibleTab(tab.windowId, { format: 'png' });
  if (!dataUrl.startsWith('data:image/png;base64,')) {
    throw new Error('evidence capture returned no PNG');
  }
  const base64 = dataUrl.slice(dataUrl.indexOf(',') + 1);
  const bytes = Uint8Array.from(atob(base64), (character) => character.charCodeAt(0));
  const bitmap = await createImageBitmap(new Blob([bytes], { type: 'image/png' }));
  const viewport = regions.viewport;
  const scaleX = bitmap.width / Math.max(1, viewport.w);
  const scaleY = bitmap.height / Math.max(1, viewport.h);
  const padding = 32;
  const target = policy.capture === 'viewport' ? null : regions.target;
  const crop = target
    ? {
        x: Math.max(0, Math.floor(target.x - padding)),
        y: Math.max(0, Math.floor(target.y - padding)),
        w: Math.min(viewport.w, Math.ceil(target.w + padding * 2)),
        h: Math.min(viewport.h, Math.ceil(target.h + padding * 2)),
      }
    : { x: 0, y: 0, w: viewport.w, h: viewport.h };
  const sx = Math.max(0, Math.floor(crop.x * scaleX));
  const sy = Math.max(0, Math.floor(crop.y * scaleY));
  const sw = Math.max(1, Math.min(bitmap.width - sx, Math.ceil(crop.w * scaleX)));
  const sh = Math.max(1, Math.min(bitmap.height - sy, Math.ceil(crop.h * scaleY)));
  if (sw < 2 || sh < 2) throw new Error('evidence crop is too small');
  const canvas = new OffscreenCanvas(sw, sh);
  const context = canvas.getContext('2d');
  if (!context) throw new Error('evidence canvas is unavailable');
  context.drawImage(bitmap, sx, sy, sw, sh, 0, 0, sw, sh);
  const maskRects = [...regions.sensitive, ...regions.mask];
  context.fillStyle = '#000000';
  for (const rect of maskRects) {
    const mx = Math.max(0, Math.floor((rect.x - crop.x) * scaleX));
    const my = Math.max(0, Math.floor((rect.y - crop.y) * scaleY));
    const mw = Math.ceil(rect.w * scaleX);
    const mh = Math.ceil(rect.h * scaleY);
    const drawW = Math.min(mw, sw - mx);
    const drawH = Math.min(mh, sh - my);
    if (drawW <= 0 || drawH <= 0) continue;
    context.fillRect(mx, my, drawW, drawH);
  }
  const blob = await canvas.convertToBlob({ type: 'image/png' });
  const buffer = await blob.arrayBuffer();
  const outputBytes = new Uint8Array(buffer);
  let binary = '';
  for (let index = 0; index < outputBytes.length; index += 0x8000) {
    binary += String.fromCharCode(...outputBytes.subarray(index, index + 0x8000));
  }
  const png = `data:image/png;base64,${btoa(binary)}`;
  const now = new Date();
  const retentionDays = Math.max(0, policy.retention_days);
  if (retentionDays <= 0) throw new Error('evidence retention is disabled');
  if (png.length > EVIDENCE_MAX_BYTES) throw new Error('evidence exceeds storage quota');
  const expires = new Date(now.getTime() + retentionDays * 24 * 60 * 60 * 1000).toISOString();
  const key = `evidence:${runId}:${stepId}`;
  await cleanupEvidenceStorage();
  await chrome.storage.local.set({
    [key]: {
      png,
      step_id: stepId,
      created_at: now.toISOString(),
      expires_at: expires,
      width: sw,
      height: sh,
    },
  });
  await cleanupEvidenceStorage();
  const retained = await chrome.storage.local.get(key);
  if (!retained[key]) throw new Error('evidence was not retained');
  const evidenceCount = (runtime.evidence_count ?? 0) + 1;
  runtime.evidence_count = evidenceCount;
  await saveRuntime({ evidence_count: evidenceCount });
}

async function startRun(
  flowId: string,
  variables: Record<string, unknown>,
  tabId: number,
): Promise<string> {
  if (activeRun) throw new Error('a run is already active');
  const flows = await getFlows();
  const stored = flows[flowId];
  if (!stored) throw new Error('flow not found');
  await validateWithEngine(stored.flow);
  const runId = `run-${crypto.randomUUID()}`;
  const engine = await createEngine();
  const driver = new ExtensionDriver(tabId, stored.flow.app_scope.value);
  activeRun = { cancelled: false, waiters: new Map() };
  currentTabId = tabId;
  decisionTimedOut = false;
  void chrome.alarms.create(HEARTBEAT_ALARM, { periodInMinutes: 1 });
  await saveRuntime({
    status: 'running',
    flow_id: flowId,
    run_id: runId,
    state: 'RUNNING',
    events: 0,
    pending: null,
    error: null,
    action_log: [],
    visuals_enriched: 0,
    visuals_attempts: 0,
    visuals_error: undefined,
    evidence_count: 0,
  });
  void (async () => {
    try {
      const result = await runFlow({
        engine,
        driver,
        flow: stored.flow,
        variables,
        hooks: {
          beforeApproval: async (summary, context) => {
            const risk = (summary as { risk?: string }).risk ?? 'normal';
            if (risk === 'normal' || !currentTabId) return;
            const step = stored.flow.steps.find((item) => item.id === context.step_id);
            const policy = effectiveEvidencePolicy(stored.flow, step);
            if (policy.capture === 'none') return;
            const snapshot = driver.lastSnapshot;
            const targetId =
              step?.target?.anchors.native_identity?.value ??
              step?.target?.anchors.semantic?.test_id;
            const candidate =
              snapshot?.candidates.find(
                (item) =>
                  Boolean(targetId) &&
                  (item.semantic?.test_id === targetId || item.native_identity?.value === targetId),
              ) ?? snapshot?.candidates.find((item) => item.in_viewport);
            await captureApprovalEvidence(
              currentTabId,
              runId,
              context.step_id,
              policy,
              candidate?.candidate_id,
            );
          },
          approve: async (summary) => {
            return (await requestDecision('approval', summary)) === true;
          },
          disambiguate: async (candidates, reason) => {
            return (await requestDecision('disambiguation', {
              candidates: candidates.slice(0, 20),
              reason,
            })) as string | null;
          },
          decideOutcome: async (error) => {
            return (
              ((await requestDecision('outcome', error)) as 'succeeded' | 'failed' | 'retry') ??
              'failed'
            );
          },
          recover: async (reason, options) => {
            return ((await requestDecision('recovery', { reason, options })) as string) ?? 'stop';
          },
          shouldCancel: () => activeRun?.cancelled === true,
          onEvent: () => {
            runtime.events = (runtime.events ?? 0) + 1;
            const now = Date.now();
            if (now - lastEventPersist > 400) {
              lastEventPersist = now;
              void saveRuntime({ events: runtime.events });
            }
          },
          onPause: async (directive) => {
            await saveRuntime({
              status: 'paused',
              pending: directive as unknown as RuntimeState['pending'],
            });
          },
        },
      });
      if (decisionTimedOut) {
        await saveRuntime({
          status: 'failed',
          state: 'FAILED',
          error: { code: 'DECISION_TIMEOUT', message: 'human decision timed out' },
          pending: null,
          summary: { status: result.status, state: result.state },
          action_log: result.actionLog,
        });
      } else {
        await saveRuntime({
          status: 'finished',
          state: result.state,
          error: result.error,
          pending: null,
          summary: { status: result.status, state: result.state },
          action_log: result.actionLog,
        });
      }
    } catch (error) {
      await saveRuntime({
        status: 'finished',
        state: 'FAILED',
        error: decisionTimedOut
          ? { code: 'DECISION_TIMEOUT', message: 'human decision timed out' }
          : { code: 'INTERNAL_ERROR', message: String((error as Error).message) },
        pending: null,
      });
    } finally {
      engine.dispose();
      activeRun = null;
      currentTabId = null;
      void chrome.alarms.clear(DECISION_ALARM);
      void chrome.alarms.clear(HEARTBEAT_ALARM);
    }
  })();
  return runId;
}

async function startRecording(tabId: number): Promise<void> {
  if (recording) throw new Error('recording already active');
  if (activeRun) throw new Error('stop the active run first');
  await ensureInjected(tabId);
  const snapshot = await tabMessage<SnapshotResult>(tabId, { type: 'ib:snapshot' });
  const initialTestIds = (snapshot?.candidates ?? [])
    .map((candidate) => candidate.semantic?.test_id)
    .filter((value): value is string => Boolean(value));
  recording = { tabId, initialTestIds };
  try {
    await saveRecorderState({
      tabId,
      active: true,
      events: [],
      warnings: [],
      started_at_wall: Date.now(),
    });
    await tabMessage(tabId, { type: 'ib:start-recording' });
  } catch (error) {
    recording = null;
    await saveRecorderState(null).catch(() => undefined);
    throw error;
  }
  void chrome.alarms.create(HEARTBEAT_ALARM, { periodInMinutes: 1 });
  await saveRuntime({
    status: 'recording',
    flow_id: undefined,
    run_id: undefined,
    error: null,
    pending: null,
  });
}

async function stopRecording(): Promise<{ flow: Flow; warnings: string[] }> {
  if (!recording) throw new Error('no active recording');
  const session = recording;
  recording = null;
  const storedState = await loadRecorderState();
  let payload: { events?: RecorderEvent[]; warnings?: string[] } | undefined;
  try {
    payload = await tabMessage<{ events: RecorderEvent[]; warnings: string[] }>(session.tabId, {
      type: 'ib:stop-recording',
    });
  } catch {
    payload = undefined;
  }
  const extensionEvents = (storedState?.events ?? []).filter(isValidRecorderEvent);
  const contentEvents = (payload?.events ?? []).filter(isValidRecorderEvent);
  const events = extensionEvents.length >= contentEvents.length ? extensionEvents : contentEvents;
  const warnings = Array.from(
    new Set([...(storedState?.warnings ?? []), ...(payload?.warnings ?? [])]),
  );
  await saveRecorderState(null);
  const built = buildFlowFromRecording(
    {
      events,
      warnings,
      started_at: storedState?.started_at_wall ?? Date.now(),
      stopped_at: Date.now(),
    },
    { initialTestIds: session.initialTestIds },
  );
  await validateWithEngine(built.flow);
  await saveFlow(built.flow);
  void chrome.alarms.clear(HEARTBEAT_ALARM);
  await saveRuntime({ status: 'idle', pending: null });
  return { flow: built.flow, warnings: built.warnings };
}

async function reconcileRuntime(reason: string): Promise<void> {
  const state = await getRuntime();
  if (!isOrphanedSession(state.status, Boolean(activeRun), Boolean(recording))) return;
  if (state.status === 'recording') await saveRecorderState(null);
  await saveRuntime({
    status: reconciledStatus(state.status),
    pending: null,
    error: {
      code: 'EXTENSION_RESTARTED',
      message: `${reason}: the service worker restarted before this session finished`,
    },
  });
}

chrome.alarms.onAlarm.addListener((alarm) => {
  if (alarm.name === DECISION_ALARM) {
    const run = activeRun;
    if (run) {
      decisionTimedOut = true;
      run.cancelled = true;
      for (const resolve of run.waiters.values()) resolve(null);
      run.waiters.clear();
      void saveRuntime({
        status: 'failed',
        pending: null,
        error: { code: 'DECISION_TIMEOUT', message: 'human decision timed out' },
      });
    } else {
      void reconcileRuntime('decision timeout');
    }
  } else if (alarm.name === HEARTBEAT_ALARM) {
    void reconcileRuntime('heartbeat');
  }
});

chrome.tabs.onUpdated.addListener((tabId, change) => {
  if (change.status === 'complete' && recording?.tabId === tabId) {
    void ensureInjected(tabId).catch(() => undefined);
  }
});

chrome.runtime.onStartup.addListener(() => void reconcileRuntime('browser startup'));
chrome.runtime.onInstalled.addListener(() => void reconcileRuntime('extension update'));

chrome.runtime.onMessage.addListener((message: Record<string, unknown>, sender, sendResponse) => {
  if (!message || typeof message !== 'object') return false;
  if (sender.id !== chrome.runtime.id) return false;
  const type = String(message['type'] ?? '');
  if (!type.startsWith('ib:')) return false;
  if (type === 'ib:recorder-state') {
    if (sender.tab?.id === undefined) {
      sendResponse({ ok: false, error: 'recorder state requires a tab sender' });
      return false;
    }
    void enqueueRecorder(() => handleRecorderStateMessage(message, sender))
      .then((response) => sendResponse(response))
      .catch((error) => sendResponse({ ok: false, error: String((error as Error).message) }));
    return true;
  }
  const ownPagePrefix = `chrome-extension://${chrome.runtime.id}/`;
  if (sender.tab && !sender.url?.startsWith(ownPagePrefix)) {
    sendResponse({ ok: false, error: 'privileged message rejected from content script' });
    return false;
  }
  void (async () => {
    try {
      switch (type) {
        case 'ib:get-runtime':
          sendResponse({ ok: true, runtime: await getRuntime() });
          return;
        case 'ib:list-flows': {
          const flows = Object.values(await getFlows());
          sendResponse({ ok: true, flows });
          return;
        }
        case 'ib:start-recording':
          await startRecording(Number(message['tabId']));
          sendResponse({ ok: true });
          return;
        case 'ib:stop-recording':
          sendResponse({ ok: true, ...(await stopRecording()) });
          return;
        case 'ib:run-flow': {
          if (message['autoApprove'] !== undefined) {
            throw new Error('autoApprove is not supported; approvals require a human decision');
          }
          const runId = await startRun(
            String(message['flowId']),
            (message['variables'] as Record<string, unknown>) ?? {},
            Number(message['tabId']),
          );
          sendResponse({ ok: true, runId });
          return;
        }
        case 'ib:decision': {
          const applied = resolveDecision(String(message['kind']), message['value']);
          sendResponse({ ok: applied });
          return;
        }
        case 'ib:cancel': {
          if (activeRun) {
            activeRun.cancelled = true;
            resolveDecision('approval', false);
            resolveDecision('disambiguation', null);
            resolveDecision('outcome', 'failed');
            resolveDecision('recovery', 'stop');
          }
          sendResponse({ ok: true });
          return;
        }
        case 'ib:delete-flow':
          await deleteFlow(String(message['flowId']));
          sendResponse({ ok: true });
          return;
        case 'ib:set-secret': {
          const alias = String(message['alias'] ?? '');
          const value = String(message['value'] ?? '');
          if (!/^[a-z][a-z0-9._-]{0,63}$/.test(alias) || value.length === 0)
            throw new Error('invalid secret');
          await chrome.storage.session.set({ [`secret:${alias}`]: value });
          sendResponse({ ok: true });
          return;
        }
        case 'ib:ping-background':
          sendResponse({ ok: true, runtime: await getRuntime() });
          return;
        default:
          sendResponse({ ok: false, error: `unknown message ${type}` });
      }
    } catch (error) {
      sendResponse({ ok: false, error: String((error as Error).message) });
    }
  })();
  return true;
});

void getRuntime();
void loadRecorderState();

void reconcileRuntime('service worker load');
