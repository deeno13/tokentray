// Synthetic-fixture tests for the Qoder sidecar contract with src/qoder.rs.
// A stand-in for @qoder-ai/qoder-agent-sdk keeps these tests offline and ensures
// no usage query runs when no local qodercli session is available.
import {test} from 'node:test';
import assert from 'node:assert/strict';
import {spawnSync} from 'node:child_process';
import {mkdtempSync, writeFileSync, cpSync, rmSync, mkdirSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join, dirname} from 'node:path';
import {fileURLToPath} from 'node:url';

const SIDECAR = join(dirname(fileURLToPath(import.meta.url)), '..', 'sidecars', 'qoder-usage.cjs');

const MOCK = (scenario) => `
const s = ${JSON.stringify(scenario)};
exports.qodercliAuth = () => ({ kind: 'qodercli' });
exports.startDaemon = async (options) => {
  if (!options.auth || options.auth.kind !== 'qodercli') throw new Error('AUTH_PAYLOAD_REQUIRED');
  if (s === 'daemon_signin') throw new Error('no signed-in qodercli session — please sign in first');
  if (s === 'daemon_plain') throw new Error('daemon handshake failed');
  const daemon = {
    async getUsageInfo() {
      process.stderr.write('QUERIED');
      if (s === 'query_unauthorized') throw new Error('unauthorized (401)');
      if (s === 'query_null') return null;
      return { totalUsagePercentage: 40, expiresAt: 1760000000000,
               userQuota: { total: 100, used: 40, remaining: 60, unit: 'credits' }, userType: 'Pro' };
    },
    async stop() {},
  };
  if (s !== 'no_auth_method') {
    daemon.auth = async () => {
      if (s === 'auth_rejects') throw new Error('AUTH_PAYLOAD_REQUIRED');
      return s !== 'auth_no_login';
    };
  }
  return daemon;
};
`;

function envelope(scenario, {sdk = true} = {}) {
  const dir = mkdtempSync(join(tmpdir(), 'tokentray-qoder-'));
  try {
    if (sdk) {
      const pkg = join(dir, 'node_modules', '@qoder-ai', 'qoder-agent-sdk');
      mkdirSync(pkg, {recursive: true});
      writeFileSync(join(pkg, 'index.js'), MOCK(scenario));
      writeFileSync(join(pkg, 'package.json'),
        JSON.stringify({name: '@qoder-ai/qoder-agent-sdk', version: '0.0.0-test', main: 'index.js'}));
    }
    cpSync(SIDECAR, join(dir, 'qoder-usage.cjs'));
    const r = spawnSync(process.execPath, [join(dir, 'qoder-usage.cjs')], {encoding: 'utf8', timeout: 30_000});
    assert.doesNotThrow(() => JSON.parse(r.stdout), `stdout must be one JSON object, got: ${JSON.stringify(r.stdout)}`);
    return {code: r.status, err: r.stderr, json: JSON.parse(r.stdout)};
  } finally {
    rmSync(dir, {recursive: true, force: true});
  }
}

test('signed-in path prints the raw getUsageInfo payload', () => {
  const {code, json} = envelope('ok');
  assert.equal(code, 0);
  assert.equal(json.usage.userQuota.remaining, 60);
  assert.equal(json.usage.totalUsagePercentage, 40);
  assert.ok(!('error' in json));
});

test('a daemon failure that names signing in is reported as needsAuth', () => {
  const {code, json} = envelope('daemon_signin');
  assert.equal(code, 1);
  assert.equal(json.error, 'needsAuth');
});

test('an unexplained daemon failure is daemon_failed, not a fake auth ask', () => {
  const {code, json} = envelope('daemon_plain');
  assert.equal(code, 1);
  assert.equal(json.error, 'daemon_failed');
});

test('a rejected usage query is needsAuth', () => {
  const {code, json} = envelope('query_unauthorized');
  assert.equal(code, 1);
  assert.equal(json.error, 'needsAuth');
});

test('a null getUsageInfo passes through as usage:null', () => {
  const {code, json} = envelope('query_null');
  assert.equal(code, 0);
  assert.equal(json.usage, null);
});

test('without the SDK beside it the script says sdk_missing', () => {
  const {code, json} = envelope('ok', {sdk: false});
  assert.equal(code, 1);
  assert.equal(json.error, 'sdk_missing');
});

test('no local sign-in says needsAuth without asking for usage', () => {
  const {code, err, json} = envelope('auth_no_login');
  assert.equal(code, 1);
  assert.equal(json.error, 'needsAuth');
  assert.ok(!err.includes('QUERIED'));
});

test('a rejected auth() is needsAuth without a usage query', () => {
  const {code, err, json} = envelope('auth_rejects');
  assert.equal(code, 1);
  assert.equal(json.error, 'needsAuth');
  assert.ok(!err.includes('QUERIED'));
});

test('a daemon without auth() still reads usage', () => {
  const {code, json} = envelope('no_auth_method');
  assert.equal(code, 0);
  assert.equal(json.usage.userQuota.remaining, 60);
});
