/** Programmatic recording helpers shared by the CLI and the e2e tests. */
import type { Page } from 'playwright';
import {
  buildFlowFromRecording,
  installHelpersInPage,
  installRecorderInPage,
  stopRecorderInPage,
  type BuildOptions,
  type RecorderState,
  type Recording,
  type SnapshotResult,
} from '@intentbridge/web-core';

const hostStores = new WeakMap<Page, { state: RecorderState | null }>();
const exposedPages = new WeakSet<Page>();

function hostStoreFor(page: Page): { state: RecorderState | null } {
  let store = hostStores.get(page);
  if (!store) {
    store = { state: null };
    hostStores.set(page, store);
  }
  return store;
}

export async function preparePage(page: Page): Promise<void> {
  const store = hostStoreFor(page);
  if (!exposedPages.has(page)) {
    exposedPages.add(page);
    await page.exposeFunction(
      '__ibHostRecorder',
      async (message: { op?: string; state?: RecorderState }) => {
        if (message?.op === 'save' && message.state) {
          store.state = message.state;
          return { ok: true };
        }
        if (message?.op === 'load') return { ok: true, state: store.state };
        if (message?.op === 'reset' || message?.op === 'clear') {
          store.state = null;
          return { ok: true };
        }
        return { ok: false };
      },
    );
  }
  // addInitScript serialises the function, so a second function reference would
  // be lost. Inline both so a navigated document can restore recorder state
  // from the isolated host bridge instead of page-writable sessionStorage.
  const init = `(${installHelpersInPage.toString()})();\n(function(){try{(${installRecorderInPage.toString()})({restoreOnly:true});}catch(e){}})();`;
  await page.addInitScript({ content: init });
  try {
    await page.evaluate(installHelpersInPage);
  } catch {
    /* about:blank */
  }
}

export interface RecordingSession {
  initialTestIds: string[];
  initialUrl: string;
}

export async function startRecording(page: Page): Promise<RecordingSession> {
  await preparePage(page);
  const snapshot = (await page.evaluate(() => {
    const helpers = (window as unknown as Record<string, any>).__ibHelpers;
    return helpers?.snapshot({ max: 400 }) ?? null;
  })) as SnapshotResult | null;
  const initialTestIds = (snapshot?.candidates ?? [])
    .map((candidate) => candidate.semantic?.test_id)
    .filter((value): value is string => Boolean(value));
  await page.evaluate(installRecorderInPage, { reset: true });
  return { initialTestIds, initialUrl: page.url() };
}

export async function stopRecording(page: Page): Promise<Recording> {
  const recording = (await page.evaluate(stopRecorderInPage)) as Recording;
  try {
    await page.evaluate(() => {
      const host = (window as unknown as Record<string, any>).__ibHostRecorder;
      return typeof host === 'function' ? host({ op: 'clear' }) : undefined;
    });
  } catch {
    /* host bridge may be unavailable after navigation */
  }
  return recording;
}

export async function recordFlow(
  page: Page,
  perform: () => Promise<void>,
  options: BuildOptions = {},
): Promise<{
  recording: Recording;
  flow: ReturnType<typeof buildFlowFromRecording>['flow'];
  warnings: string[];
}> {
  const session = await startRecording(page);
  await perform();
  await page.waitForTimeout(450);
  const recording = await stopRecording(page);
  const built = buildFlowFromRecording(recording, {
    ...options,
    initialTestIds: options.initialTestIds ?? session.initialTestIds,
  });
  return { recording, flow: built.flow, warnings: built.warnings };
}
