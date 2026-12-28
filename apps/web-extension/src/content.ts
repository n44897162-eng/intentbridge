/**
 * MV3 content script: DOM observation, recording and DOM-level actions.
 * It is injected only on the tab the user explicitly activates.
 */
import {
  installHelpersInPage,
  installRecorderInPage,
  stopRecorderInPage,
  type ActionRequest,
  type Recording,
} from '@intentbridge/web-core';

type SnapshotFn = (args?: { max?: number }) => unknown;

interface Installed {
  version: number;
}

(() => {
  const root = window as unknown as Record<string, any>;
  if (root.__ibExtensionContent?.version === 1) return;
  root.__ibExtensionContent = { version: 1 } satisfies Installed;

  installHelpersInPage();
  try {
    installRecorderInPage({ restoreOnly: true });
  } catch {
    /* no recording in this document */
  }

  function helpers(): {
    snapshot: SnapshotFn;
    candidateFor: (element: Element) => unknown;
    clearMarkers: () => void;
    stableMs: () => number;
  } {
    const api = root.__ibHelpers;
    if (!api) throw new Error('snapshot helpers missing');
    return api;
  }

  function cssEscape(value: string): string {
    const css = (window as unknown as { CSS?: { escape?: (input: string) => string } }).CSS;
    if (css?.escape) return css.escape(value);
    return value.replace(/[^a-zA-Z0-9_-]/g, (char) => `\\${char}`);
  }

  function deepFind(rootNode: Document | ShadowRoot, candidateId: string): Element | null {
    const selector = `[data-ib-candidate="${cssEscape(candidateId)}"]`;
    const direct = rootNode.querySelector(selector);
    if (direct) return direct;
    for (const element of Array.from(rootNode.querySelectorAll('*'))) {
      const shadow = (element as HTMLElement).shadowRoot;
      if (shadow) {
        const found = deepFind(shadow, candidateId);
        if (found) return found;
      }
    }
    return null;
  }

  function deepQueryAll(rootNode: Document | ShadowRoot, selector: string): Element[] {
    const results: Element[] = [];
    try {
      results.push(...Array.from(rootNode.querySelectorAll(selector)));
    } catch {
      return results;
    }
    for (const element of Array.from(rootNode.querySelectorAll('*'))) {
      const shadow = (element as HTMLElement).shadowRoot;
      if (shadow) results.push(...deepQueryAll(shadow, selector));
    }
    return results;
  }

  function setInputValue(element: HTMLInputElement | HTMLTextAreaElement, value: string): void {
    if ((element as HTMLElement).isContentEditable) {
      element.textContent = value;
      element.dispatchEvent(
        new InputEvent('input', { bubbles: true, inputType: 'insertText', data: value }),
      );
      element.dispatchEvent(new Event('change', { bubbles: true }));
      return;
    }
    const prototype =
      element instanceof HTMLTextAreaElement
        ? HTMLTextAreaElement.prototype
        : HTMLInputElement.prototype;
    const setter = Object.getOwnPropertyDescriptor(prototype, 'value')?.set;
    if (setter) setter.call(element, value);
    else element.value = value;
    element.dispatchEvent(new Event('input', { bubbles: true }));
    element.dispatchEvent(new Event('change', { bubbles: true }));
  }

  function evidenceRegions(
    candidateId: string | null,
    maskSelectors: string[],
    maskText: boolean,
  ): {
    target: { x: number; y: number; w: number; h: number } | null;
    sensitive: Array<{ x: number; y: number; w: number; h: number }>;
    mask: Array<{ x: number; y: number; w: number; h: number }>;
    viewport: { w: number; h: number };
  } {
    const viewport = { w: window.innerWidth, h: window.innerHeight };
    const targetElement = candidateId ? deepFind(document, candidateId) : null;
    let target: { x: number; y: number; w: number; h: number } | null = null;
    if (targetElement) {
      const rect = targetElement.getBoundingClientRect();
      if (rect.width > 0 && rect.height > 0) {
        target = { x: rect.left, y: rect.top, w: rect.width, h: rect.height };
      }
    }
    const collect = (
      selectors: string[],
    ): Array<{ x: number; y: number; w: number; h: number }> => {
      const rects: Array<{ x: number; y: number; w: number; h: number }> = [];
      for (const selector of selectors) {
        if (typeof selector !== 'string' || selector.trim() === '') continue;
        try {
          for (const element of deepQueryAll(document, selector)) {
            const rect = element.getBoundingClientRect();
            if (rect.width > 0 && rect.height > 0) {
              rects.push({ x: rect.left, y: rect.top, w: rect.width, h: rect.height });
            }
          }
        } catch {
          /* invalid selector */
        }
      }
      return rects;
    };
    const sensitive = collect([
      'input[type="password"]',
      'input[autocomplete="one-time-code"]',
      'input[autocomplete*="password" i]',
      'textarea[autocomplete*="password" i]',
      '[aria-label*="password" i]',
      '[aria-label*="passcode" i]',
      '[aria-label*="otp" i]',
      '[aria-label*="one-time" i]',
      '[aria-label*="密码"]',
      '[aria-label*="验证码"]',
    ]);
    const mask = collect(maskSelectors);
    if (maskText) {
      const textSelectors = [
        'h1',
        'h2',
        'h3',
        'h4',
        'h5',
        'h6',
        'p',
        'span',
        'label',
        'li',
        'td',
        'th',
        'dt',
        'dd',
        'a',
        'button',
        'strong',
        'em',
        'small',
        'code',
        'pre',
        'blockquote',
        'input',
        'textarea',
        'select',
        '[contenteditable="true"]',
      ];
      const bounds = target ?? { x: 0, y: 0, w: viewport.w, h: viewport.h };
      const textRects = collect(textSelectors).filter(
        (rect) =>
          rect.x < bounds.x + bounds.w &&
          rect.x + rect.w > bounds.x &&
          rect.y < bounds.y + bounds.h &&
          rect.y + rect.h > bounds.y,
      );
      mask.push(...textRects.slice(0, 200));
    }
    return { target, sensitive, mask, viewport };
  }

  function performAct(request: ActionRequest): {
    text?: string;
    error?: { code: string; message: string };
  } {
    if (!request.candidate_id) {
      return { error: { code: 'TARGET_NOT_FOUND', message: 'no candidate id' } };
    }
    const element = deepFind(document, request.candidate_id);
    if (!element) {
      return { error: { code: 'STALE_TARGET', message: 'candidate is no longer attached' } };
    }
    const action = request.action;
    try {
      if (action === 'click') {
        (element as HTMLElement).click();
        return {};
      }
      if (action === 'input') {
        const field = element as HTMLInputElement | HTMLTextAreaElement;
        if (field.disabled || (field as HTMLInputElement).readOnly) {
          return { error: { code: 'PRECONDITION_FAILED', message: 'field is not editable' } };
        }
        field.focus();
        const incoming = String(request.params['value'] ?? '');
        const current = (field as HTMLElement).isContentEditable
          ? (field.textContent ?? '')
          : field.value;
        const next = request.params['clear_first'] === false ? `${current}${incoming}` : incoming;
        setInputValue(field, next);
        if (request.params['submit'] === true) {
          if (field.form) field.form.requestSubmit();
          else
            field.dispatchEvent(
              new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true }),
            );
        }
        return {};
      }
      if (action === 'select') {
        const select = element as HTMLSelectElement;
        const by = String(request.params['by'] ?? 'value');
        const raw = String(request.params['value'] ?? '');
        let option: HTMLOptionElement | undefined;
        if (by === 'label') {
          option = Array.from(select.options).find(
            (item) => (item.label || item.textContent || '').trim() === raw,
          );
        } else if (by === 'index') {
          option = select.options.item(Number(raw)) ?? undefined;
        } else {
          option = Array.from(select.options).find((item) => item.value === raw);
        }
        if (!option) {
          return { error: { code: 'PRECONDITION_FAILED', message: 'select option not found' } };
        }
        select.value = option.value;
        select.dispatchEvent(new Event('change', { bubbles: true }));
        return {};
      }
      if (action === 'scroll') {
        const direction = String(request.params['direction'] ?? 'down');
        const amount = Number(request.params['amount'] ?? 600);
        const signed = direction === 'up' || direction === 'left' ? -amount : amount;
        element.scrollIntoView({ block: 'center' });
        if (direction === 'left' || direction === 'right') window.scrollBy(signed, 0);
        else window.scrollBy(0, signed);
        return {};
      }
      if (action === 'read-text') {
        const field = element as HTMLInputElement;
        const text =
          typeof field.value === 'string' && field.tagName !== 'BUTTON'
            ? field.value
            : ((element as HTMLElement).innerText ?? element.textContent ?? '');
        return { text: String(text).slice(0, Number(request.params['max_chars'] ?? 10_000)) };
      }
      return { error: { code: 'UNSUPPORTED_CAPABILITY', message: `unsupported action ${action}` } };
    } catch (error) {
      return {
        error: { code: 'INTERNAL_ERROR', message: String((error as Error).message).slice(0, 300) },
      };
    }
  }

  chrome.runtime.onMessage.addListener(
    (message: Record<string, unknown>, _sender, sendResponse) => {
      const type = String(message['type'] ?? '');
      if (!type.startsWith('ib:')) return false;
      void (async () => {
        try {
          if (type === 'ib:ping') {
            sendResponse({ ok: true, url: location.href });
            return;
          }
          if (type === 'ib:snapshot') {
            sendResponse({ ok: true, snapshot: helpers().snapshot({ max: 400 }) });
            return;
          }
          if (type === 'ib:facts') {
            sendResponse({
              ok: true,
              facts: {
                url: location.href,
                origin: location.origin,
                title: document.title,
                window_stable_ms: helpers().stableMs(),
              },
            });
            return;
          }
          if (type === 'ib:start-recording') {
            installRecorderInPage({ reset: true });
            sendResponse({ ok: true });
            return;
          }
          if (type === 'ib:stop-recording') {
            const recording = (await stopRecorderInPage()) as Recording;
            sendResponse({ ok: true, recording });
            return;
          }
          if (type === 'ib:act') {
            sendResponse({ ok: true, result: performAct(message['request'] as ActionRequest) });
            return;
          }
          if (type === 'ib:evidence-regions') {
            const candidateId =
              typeof message['candidateId'] === 'string' ? message['candidateId'] : null;
            const maskSelectors = Array.isArray(message['maskSelectors'])
              ? (message['maskSelectors'] as unknown[]).filter(
                  (item): item is string => typeof item === 'string',
                )
              : [];
            const maskText = message['maskText'] !== false;
            sendResponse({
              ok: true,
              regions: evidenceRegions(candidateId, maskSelectors, maskText),
            });
            return;
          }
          if (type === 'ib:state') {
            sendResponse({ ok: true, recording: Boolean(root.__ibRecorder) });
            return;
          }
          sendResponse({ ok: false, error: `unknown message ${type}` });
        } catch (error) {
          sendResponse({ ok: false, error: String((error as Error).message) });
        }
      })();
      return true;
    },
  );
})();
