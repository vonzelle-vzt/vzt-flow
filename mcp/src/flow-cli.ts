// Standalone (no-daemon) fallback: shells out to the `flow` CLI binary.

import { execFile } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

/**
 * Resolves the `flow` binary. Order:
 *   1. `VZT_FLOW_BIN` env var (the documented name — every install script,
 *      README snippet, and release note tells users to set this one).
 *   2. `FLOW_BIN` — deprecated alias, kept so anyone already relying on the
 *      old var name doesn't silently break.
 *   3. The real locations `scripts/install.sh` installs `flow` to: prefers
 *      `/usr/local/bin` (already on PATH for most users), falling back to
 *      `~/.local/bin` when `/usr/local/bin` isn't writable. On Windows, the
 *      installer places `flow.exe` under
 *      `%LOCALAPPDATA%\Programs\vzt-flow\bin`.
 *   4. The dev-tree build output (`~/vzt-flow/target/release/flow`) — last
 *      resort before bare `flow`, kept only because this MCP server is
 *      developed alongside vzt-flow in-repo and a contributor may be running
 *      it against a local build that was never `install.sh`'d.
 *   5. Bare `flow`/`flow.exe` on PATH.
 */
export function resolveFlowBin(): string {
  if (process.env.VZT_FLOW_BIN) return process.env.VZT_FLOW_BIN;
  if (process.env.FLOW_BIN) return process.env.FLOW_BIN;

  const isWindows = process.platform === "win32";
  const exeName = isWindows ? "flow.exe" : "flow";

  const installedCandidates = isWindows
    ? [path.join(process.env.LOCALAPPDATA ?? path.join(os.homedir(), "AppData", "Local"), "Programs", "vzt-flow", "bin", "flow.exe")]
    : ["/usr/local/bin/flow", path.join(os.homedir(), ".local", "bin", "flow")];

  for (const candidate of installedCandidates) {
    if (fs.existsSync(candidate)) return candidate;
  }

  const knownBuild = path.join(os.homedir(), "vzt-flow", "target", "release", exeName);
  if (fs.existsSync(knownBuild)) return knownBuild;

  return exeName;
}

export function runFlowCli(args: string[], timeoutMs: number): Promise<string> {
  return new Promise((resolve, reject) => {
    execFile(
      resolveFlowBin(),
      args,
      { timeout: timeoutMs, maxBuffer: 16 * 1024 * 1024 },
      (err, stdout, stderr) => {
        if (err) {
          const msg = stderr?.toString().trim() || err.message;
          reject(new Error(msg));
          return;
        }
        resolve(stdout.toString());
      },
    );
  });
}

/**
 * Extracts the transcript body from `flow transcribe`'s human-readable
 * output (it prints diagnostics to stdout too, bracketed by
 * "--- Transcript ---" / "------------------" markers) — this is a fallback
 * path only; the daemon-first path gets clean JSON instead.
 */
export function extractTranscript(cliOutput: string): string {
  const match = cliOutput.match(/--- Transcript ---\n([\s\S]*?)\n-+\n/);
  return match ? match[1].trim() : cliOutput.trim();
}

/**
 * Media duration in seconds via ffprobe, or null if it can't be determined.
 *
 * `flow` already shells out to ffmpeg for anything that isn't a wav, so
 * ffprobe is a safe assumption on any machine where transcription works at
 * all — but a missing or unreadable file must degrade to "unknown", not throw,
 * because the only thing this is used for is sizing a timeout.
 */
export function mediaDurationSec(file: string): Promise<number | null> {
  return new Promise((resolve) => {
    execFile(
      process.env.VZT_FFPROBE || "ffprobe",
      ["-v", "error", "-show_entries", "format=duration", "-of", "default=nw=1:nk=1", file],
      { timeout: 15_000 },
      (err, stdout) => {
        if (err) return resolve(null);
        const secs = Number.parseFloat(stdout.toString().trim());
        resolve(Number.isFinite(secs) && secs > 0 ? secs : null);
      },
    );
  });
}

/**
 * How long to allow a transcription of `durationSec` of audio.
 *
 * The old flat 60s cap was the binding constraint on this whole tool: the Rust
 * daemon already scales its own timeout to `audio_duration + 60s`, so a file
 * of any real length was killed by the CLIENT while the server was still
 * working — and it failed at the END of the wait, having done all the work.
 *
 * Parakeet runs at roughly 0.2x realtime on Apple Silicon; 4x realtime plus
 * two minutes leaves a wide margin for a cold model load and a slower machine.
 */
export function transcribeTimeoutMs(durationSec: number | null): number {
  if (durationSec == null) return 30 * 60_000; // unknown length: allow 30 minutes
  return Math.max(120_000, Math.ceil(durationSec * 4_000) + 120_000);
}

/** Parse `flow transcribe --json` stdout: one JSON object, located defensively. */
export function parseFlowJson(stdout: string): unknown {
  const start = stdout.indexOf("{");
  const end = stdout.lastIndexOf("}");
  if (start < 0 || end < start) {
    throw new Error("no JSON object in `flow transcribe --json` output (is the flow binary up to date?)");
  }
  return JSON.parse(stdout.slice(start, end + 1));
}
