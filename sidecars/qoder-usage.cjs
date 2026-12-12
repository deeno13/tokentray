// qoder-usage.cjs — Sidecar that queries Qoder account usage via the official SDK.
// Adapted from CodeNotch's MIT Windows sidecar (commit 64fcbe3ed008c69a507311cb5981e12b17c46feb).
// Spawned by src/qoder.rs; prints one JSON object on stdout, exits 0 with {usage} or 1 with {error, message}.
// Auth: reuses the local signed-in qodercli session via qodercliAuth(), read-only. No sign-in,
// cookie store, or credential write is performed here.

(async () => {
  let sdk;
  try {
    sdk = require('@qoder-ai/qoder-agent-sdk');
  } catch (e) {
    process.stdout.write(JSON.stringify({ error: 'sdk_missing', message: e.message }));
    process.exit(1);
  }

  const { startDaemon, qodercliAuth } = sdk;
  let daemon = null;
  let out;
  let code = 0;

  try {
    // The handshake starts the runtime and can take ~18s cold; the default 15s failed it.
    try {
      daemon = await startDaemon({ auth: qodercliAuth(), initializeTimeoutMs: 60_000 });
    } catch (e) {
      const msg = e?.message || String(e);
      out = { error: /auth|login|credential|sign.?in|token/i.test(msg) ? 'needsAuth' : 'daemon_failed', message: msg };
      code = 1;
      return;
    }

    // The documented signal for "no local login": the daemon borrows the qodercli
    // session read-only and answers false when it finds none.
    if (typeof daemon.auth === 'function') {
      let landed = false;
      try {
        landed = await daemon.auth();
      } catch (e) {
        out = { error: 'needsAuth', message: e?.message || String(e) };
        code = 1;
        return;
      }
      if (!landed) {
        out = { error: 'needsAuth', message: 'qodercli has no stored sign-in to borrow' };
        code = 1;
        return;
      }
    }

    try {
      const usage = await daemon.getUsageInfo();
      out = { usage: usage ?? null };
    } catch (e) {
      const msg = e?.message || String(e);
      out = { error: /auth|login|unauthorized|forbidden|credential/i.test(msg) ? 'needsAuth' : 'query_failed', message: msg };
      code = 1;
    }
  } finally {
    if (daemon) {
      try {
        await daemon.stop();
      } catch (_) {}
    }
    process.stdout.write(JSON.stringify(out ?? { error: 'query_failed', message: 'the sidecar produced no result' }));
    process.exit(code);
  }
})();
