import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { describe, expect, it } from 'vitest';
import { createFlow, loadFlow, validateFlow, type Flow } from '@intentbridge/action-ir';
import { previewParams, redact, validateRunEventStream } from '@intentbridge/protocol';
import { launchScopeViolation } from '@intentbridge/web-core';
import {
  coerceFlowVariables,
  effectiveEvidencePolicy,
  isPathInside,
} from '@intentbridge/web-shell';

const ROOT = resolve(__dirname, '../..');
const web = JSON.parse(
  readFileSync(resolve(ROOT, 'fixtures/flows/web-basic.flow.json'), 'utf8'),
) as Flow;
const windows = JSON.parse(
  readFileSync(resolve(ROOT, 'fixtures/flows/windows-basic.flow.json'), 'utf8'),
) as Flow;
const android = JSON.parse(
  readFileSync(resolve(ROOT, 'fixtures/flows/android-basic.flow.json'), 'utf8'),
) as Flow;

function clone<T>(value: T): T {
  return JSON.parse(JSON.stringify(value)) as T;
}

function rules(flow: unknown): string[] {
  return validateFlow(flow).errors.map((error) => error.rule);
}

describe('launch scope binding (F-003)', () => {
  it('rejects a web launch URL outside app_scope', () => {
    const flow = clone(web);
    (flow.steps[0]!.params as { url?: string }).url = 'https://evil.example/';
    expect(rules(flow)).toContain('step.launch-origin-mismatch');
  });

  it('rejects a web launch app_id outside app_scope', () => {
    const flow = clone(web);
    (flow.steps[0]!.params as { app_id?: string }).app_id = 'https://evil.example';
    expect(rules(flow)).toContain('step.launch-app-id-mismatch');
  });

  it('rejects windows and android launch app_id mismatches', () => {
    const win = clone(windows);
    (win.steps[0]!.params as { app_id?: string }).app_id = 'evil.exe';
    expect(rules(win)).toContain('step.launch-app-id-mismatch');
    const droid = clone(android);
    (droid.steps[0]!.params as { app_id?: string }).app_id = 'com.evil.app';
    expect(rules(droid)).toContain('step.launch-app-id-mismatch');
  });

  it('checks launch scope again in the host loop', () => {
    expect(
      launchScopeViolation(web, { app_id: 'http://127.0.0.1:4317', url: 'http://127.0.0.1:4317/' }),
    ).toBeNull();
    expect(
      launchScopeViolation(web, { app_id: 'http://127.0.0.1:4317', url: 'http://127.0.0.1:4318/' }),
    ).toContain('origin');
    expect(
      launchScopeViolation(web, { app_id: 'https://evil.example', url: 'http://127.0.0.1:4317/' }),
    ).toContain('app_id');
    expect(launchScopeViolation(android, { app_id: 'com.evil.app' })).toContain('app_id');
  });
});

describe('loopback and evidence policy parity (F-005/F-006)', () => {
  it('rejects lookalike loopback hostnames', () => {
    for (const origin of ['http://localhost.evil.com', 'http://127.0.0.1.evil.com']) {
      const flow = clone(web);
      flow.app_scope = { kind: 'web-origin', value: origin };
      (flow.steps[0]!.params as { app_id?: string; url?: string }).app_id = origin;
      (flow.steps[0]!.params as { app_id?: string; url?: string }).url = `${origin}/`;
      expect(rules(flow), origin).toContain('app-scope.insecure-origin');
    }
  });

  it('merges flow defaults evidence_policy for sensitive steps', () => {
    const flow = clone(web);
    flow.defaults = { evidence_policy: { mask_text: false } };
    flow.steps[2]!.risk = 'sensitive';
    expect(rules(flow)).toContain('step.evidence-leaks-sensitive');
  });

  it('treats secret:// inputs as sensitive for evidence policy', () => {
    const flow = clone(web);
    flow.defaults = { evidence_policy: { mask_text: false } };
    (flow.steps[1]!.params as { value: string }).value = 'secret://bank-pin';
    expect(rules(flow)).toContain('step.evidence-leaks-sensitive');
  });

  it('merges defaults and step evidence policy in the shell', () => {
    const flow = clone(web);
    flow.defaults = {
      evidence_policy: {
        capture: 'viewport',
        retention_days: 3,
        mask_text: true,
        mask_selectors: ['#a'],
      },
    };
    flow.steps[1]!.evidence_policy = { mask_text: false, mask_selectors: ['#b'] };
    const policy = effectiveEvidencePolicy(flow, flow.steps[1]);
    expect(policy.capture).toBe('viewport');
    expect(policy.retention_days).toBe(3);
    expect(policy.mask_text).toBe(false);
    expect(policy.mask_selectors).toEqual(['#b']);
  });
});

describe('Action IR builder and migration (F-018)', () => {
  it('creates a schema-valid UUID flow_id', () => {
    const flow = createFlow({
      name: 'uuid test',
      platform: 'web',
      appScope: { kind: 'web-origin', value: 'http://127.0.0.1:4317' },
    });
    expect(flow.flow_id).toMatch(/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i);
  });

  it('merges step.params with mapped fields during 0.9.0 migration', () => {
    const legacy = {
      schemaVersion: '0.9.0',
      flowId: '22222222-2222-4222-8222-222222222222',
      name: 'legacy',
      platform: 'web',
      appScope: { kind: 'web-origin', value: 'http://127.0.0.1:4317' },
      variables: [],
      permissions: ['read-ui', 'read-screen', 'type'],
      steps: [
        {
          id: 'type-keyword',
          type: 'input',
          selector: '#keyword',
          value: 'hello',
          params: { clear_first: false, typing_delay_ms: 5 },
        },
      ],
    };
    const result = loadFlow(legacy);
    const raw = result.raw as { steps: Array<{ params?: Record<string, unknown> }> };
    expect(raw.steps[0]?.params).toMatchObject({
      clear_first: false,
      typing_delay_ms: 5,
      value: 'hello',
    });
  });

  it('reports malformed array elements instead of throwing', () => {
    const legacy = {
      schemaVersion: '0.9.0',
      flowId: '22222222-2222-4222-8222-222222222222',
      name: 'legacy',
      platform: 'web',
      appScope: { kind: 'web-origin', value: 'http://127.0.0.1:4317' },
      variables: [null],
      permissions: [],
      steps: [null],
    };
    expect(() => loadFlow(legacy)).not.toThrow();
    const result = loadFlow(legacy);
    const diagnostics = result.report.diagnostics.map((item) => item.rule);
    expect(diagnostics).toContain('migration.invalid-variable');
    expect(diagnostics).toContain('migration.invalid-step');
  });
});

describe('path containment and variable coercion (F-017/F-019/F-020)', () => {
  it('rejects sibling directories sharing a prefix', () => {
    if (process.platform === 'win32') {
      expect(isPathInside('C:\\data\\evidence', 'C:\\data\\evidence\\a.png')).toBe(true);
      expect(isPathInside('C:\\data\\evidence', 'C:\\data\\evidence-other\\a.png')).toBe(false);
    }
    expect(isPathInside('/data/evidence', '/data/evidence/a.png')).toBe(true);
    expect(isPathInside('/data/evidence', '/data/evidence/../secret')).toBe(false);
    expect(isPathInside('/data/evidence', '/data/evidence')).toBe(false);
  });

  it('rejects arrays, objects and whitespace-only required values', () => {
    const flow = clone(web);
    flow.variables = [
      { name: 'keyword', type: 'string', required: true },
      { name: 'count', type: 'number', required: true },
      { name: 'enabled', type: 'boolean', required: true },
    ];
    const result = coerceFlowVariables(flow, {
      keyword: ['a'],
      count: { n: 1 },
      enabled: '   ',
    });
    expect(result.errors).toEqual(
      expect.arrayContaining([
        'variable keyword must be a string, number or boolean',
        'variable count must be a string, number or boolean',
        'missing required variable: enabled',
      ]),
    );
    expect(result.variables).toEqual({});
  });
});

describe('protocol redaction and event stream guards (F-023)', () => {
  it('masks non-string sensitive values and keeps secret references readable', () => {
    const preview = previewParams({
      password: ['a', 'b'],
      token: { nested: 'x' },
      value: 'secret://bank-pin',
    });
    expect(preview.password).toBe('«redacted»');
    expect(preview.token).toBe('«redacted»');
    expect(preview.value).toBe('secret://bank-pin');
    expect(redact({ password: 'secret://bank-pin' }).password).toBe('secret://bank-pin');
    const diagnostic = redact({ text: 'page text', context: { url: 'https://example.test' } });
    expect(diagnostic.text).toBe('«redacted»');
    expect(diagnostic.context).toBe('«redacted»');
  });

  it('does not throw on null events in a stream', () => {
    expect(() => validateRunEventStream([null as never], 'run-12345678')).not.toThrow();
    expect(validateRunEventStream([null as never], 'run-12345678').length).toBeGreaterThan(0);
  });
});
