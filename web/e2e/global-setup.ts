/**
 * Starts an isolated `horsie-server` for the E2E suite: a fresh temp data dir seeded with the
 * offline Demo provider (scripts/seed-demo-space.py), a throwaway HOME next to it, a free
 * loopback port and a random bearer token. It never touches ~/.horsie or a running Horsie.app.
 */
import { spawn, spawnSync, type ChildProcess } from "node:child_process";
import { randomBytes } from "node:crypto";
import { existsSync, mkdtempSync, openSync, realpathSync, rmSync } from "node:fs";
import { createServer } from "node:net";
import { homedir, tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "../..");

function freePort(): Promise<number> {
  return new Promise((done, fail) => {
    const srv = createServer();
    srv.once("error", fail);
    srv.listen(0, "127.0.0.1", () => {
      const addr = srv.address();
      srv.close(() =>
        typeof addr === "object" && addr ? done(addr.port) : fail(new Error("no free port")),
      );
    });
  });
}

/** Refuses any path inside the user's home Horsie / Ti data (live app data and workspaces). */
function assertIsolated(dir: string) {
  const real = realpathSync(dir);
  for (const live of [".horsie", ".ti"].map((d) => join(homedir(), d))) {
    if (real === live || real.startsWith(`${live}/`)) {
      throw new Error(`refusing to run E2E inside live Horsie data: ${real}`);
    }
  }
}

async function waitForHealth(base: string, server: ChildProcess, logPath: string) {
  const deadline = Date.now() + 60_000;
  while (Date.now() < deadline) {
    if (server.exitCode !== null) {
      throw new Error(`horsie-server exited early (code ${server.exitCode}); see ${logPath}`);
    }
    try {
      const res = await fetch(`${base}/api/v1/auth/status`);
      if (res.ok) return;
    } catch {
      // not up yet
    }
    await new Promise((r) => setTimeout(r, 250));
  }
  throw new Error(`horsie-server did not become healthy within 60s; see ${logPath}`);
}

export default async function globalSetup() {
  const serverBin = resolve(REPO_ROOT, process.env.HORSIE_SERVER_BIN ?? "target/debug/horsie-server");
  if (!existsSync(serverBin)) {
    throw new Error(
      `horsie-server binary not found at ${serverBin}. Build it (cargo build -p horsie-server) ` +
        "or set HORSIE_SERVER_BIN.",
    );
  }

  // Always under /tmp (not $TMPDIR), far from ~/.horsie.
  const root = mkdtempSync("/tmp/horsie-e2e-");
  try {
    return await startIsolatedServer(serverBin, root);
  } catch (err) {
    if (process.env.HORSIE_E2E_KEEP !== "1") rmSync(root, { recursive: true, force: true });
    throw err;
  }
}

async function startIsolatedServer(serverBin: string, root: string) {
  assertIsolated(root);
  const dataDir = join(root, "data");
  const homeDir = `${dataDir}-home`; // created by the seed script
  const seed = spawnSync(
    "python3",
    [
      join(REPO_ROOT, "scripts/seed-demo-space.py"),
      "--server-bin",
      serverBin,
      "--data-dir",
      dataDir,
      "--theme",
      "light",
    ],
    { stdio: "inherit" },
  );
  if (seed.status !== 0) throw new Error(`seeding the demo data dir failed (exit ${seed.status})`);
  assertIsolated(dataDir);
  assertIsolated(homeDir);

  const token = randomBytes(24).toString("hex");
  const logPath = join(root, "server.log");
  let server: ChildProcess | undefined;
  let base = "";
  // The free port is probed then released, so another process may grab it first: retry.
  for (let attempt = 1; server === undefined; attempt++) {
    const port = await freePort();
    base = `http://127.0.0.1:${port}`;
    const log = openSync(logPath, "w");
    const child = spawn(
      serverBin,
      ["--data-dir", dataDir, "--bind", `127.0.0.1:${port}`, "--token", token],
      {
        stdio: ["ignore", log, log],
        // Minimal env (no HORSIE_DATA_DIR / API keys); the throwaway HOME hides CLI logins.
        env: {
          HOME: homeDir,
          PATH: "/usr/bin:/bin:/usr/sbin:/sbin",
          TMPDIR: tmpdir(),
          RUST_LOG: "warn",
        },
      },
    );
    try {
      await waitForHealth(base, child, logPath);
      server = child;
    } catch (err) {
      child.kill("SIGKILL");
      if (attempt >= 3) throw err;
    }
  }
  const running = server;

  // Inherited by the test workers.
  process.env.HORSIE_E2E_BASE_URL = base;
  process.env.HORSIE_E2E_TOKEN = token;
  console.log(`[e2e] horsie-server ${base} (data dir ${dataDir}, log ${logPath})`);

  return async () => {
    await new Promise<void>((done) => {
      if (running.exitCode !== null || running.signalCode !== null) {
        done();
        return;
      }
      running.kill("SIGTERM");
      const timer = setTimeout(() => {
        running.kill("SIGKILL");
        done();
      }, 10_000);
      running.once("exit", () => {
        clearTimeout(timer);
        done();
      });
    });
    if (process.env.HORSIE_E2E_KEEP === "1") {
      console.log(`[e2e] kept ${root}`);
    } else {
      rmSync(root, { recursive: true, force: true });
    }
  };
}
