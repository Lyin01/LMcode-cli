import * as fs from "node:fs";
import * as path from "node:path";

/**
 * The shell command that resolves the `lm` executable on PATH.
 *
 * Windows cmd.exe has no `which` and cannot redirect to `/dev/null`, so the
 * POSIX form throws there. This lookup is centralized so the call sites
 * (channel-setup, cc-connect) cannot silently drift apart again — a past
 * divergence left channel-setup running the POSIX form on Windows, where it
 * always failed and skipped PATH resolution entirely.
 *
 * @param platform Defaults to the current platform; injectable for tests.
 */
export function lmPathLookupCommand(platform: NodeJS.Platform = process.platform): string {
  return platform === "win32" ? "where lm" : "which lm 2>/dev/null";
}

function isExecutableFile(candidate: string, platform: NodeJS.Platform): boolean {
  try {
    const stat = fs.statSync(candidate);
    if (!stat.isFile()) return false;
    if (platform !== "win32") {
      fs.accessSync(candidate, fs.constants.X_OK);
    }
    return true;
  } catch {
    return false;
  }
}

function windowsPathExtensions(env: NodeJS.ProcessEnv): string[] {
  const raw = env["PATHEXT"] ?? ".COM;.EXE;.BAT;.CMD";
  const exts = raw
    .split(";")
    .map((ext) => ext.trim())
    .filter((ext) => ext.length > 0)
    .map((ext) => (ext.startsWith(".") ? ext : `.${ext}`));
  return exts.length > 0 ? exts : [".EXE", ".CMD", ".BAT", ".COM"];
}

/**
 * Resolve the first `lm` executable found on PATH, or `undefined` if none.
 *
 * Scans explicit absolute PATH directories directly instead of invoking
 * `where lm` (which implicitly searches CWD first on Windows and can be
 * hijacked by an untrusted `lm.cmd` in the opened repository).
 */
export function resolveLmOnPath(
  env: NodeJS.ProcessEnv = process.env,
  platform: NodeJS.Platform = process.platform,
): string | undefined {
  const rawPath = platform === "win32" ? (env["Path"] ?? env["PATH"] ?? "") : (env["PATH"] ?? "");
  if (rawPath.length === 0) return undefined;

  const pathApi = platform === "win32" ? path.win32 : path.posix;
  const entries = rawPath
    .split(pathApi.delimiter)
    .map((segment) => segment.trim().replace(/^"(.*)"$/, "$1"))
    .filter((segment) => segment.length > 0 && pathApi.isAbsolute(segment));

  const candidatesPerDir =
    platform === "win32"
      ? ["lm", ...windowsPathExtensions(env).map((ext) => `lm${ext.toLowerCase()}`)]
      : ["lm"];

  for (const dir of entries) {
    for (const fileName of candidatesPerDir) {
      const fullPath = pathApi.join(dir, fileName);
      if (isExecutableFile(fullPath, platform)) {
        return fullPath;
      }
    }
  }
  return undefined;
}
