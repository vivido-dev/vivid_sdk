import { closeSync, openSync, readSync } from "node:fs";

/** Bun 1.3 on musl can omit both libc fields from its process report. */
function hasMappedMusl(arch: string): boolean {
  let fd: number | undefined;
  try {
    fd = openSync("/proc/self/maps", "r");
    const maps = Buffer.alloc(256 * 1024);
    let used = 0;
    while (used < maps.length) {
      const count = readSync(fd, maps, used, maps.length - used, null);
      if (count === 0) break;
      used += count;
    }
    const machine = arch === "arm64" ? "aarch64" : "x86_64";
    return maps.subarray(0, used).includes(`/ld-musl-${machine}.so.1\n`);
  } catch {
    return false;
  } finally {
    if (fd !== undefined) closeSync(fd);
  }
}

/** The npm constraint and package suffix for the running native ABI. */
export function nativeTarget(
  platform: string = process.platform,
  arch: string = process.arch,
  readReport?: () => unknown,
  denoTarget: string | undefined = (globalThis as { Deno?: { build?: { target?: string } } }).Deno?.build?.target,
): { suffix: string; libc?: "glibc" | "musl" } {
  if (!["darwin", "linux", "win32"].includes(platform) || !["arm64", "x64"].includes(arch)) {
    throw new Error(`unsupported Vivid native addon target ${platform}-${arch}`);
  }
  if (platform !== "linux") return { suffix: `${platform}-${arch}` };

  // Deno's build target identifies its ABI without requesting system information.
  const triple = denoTarget?.match(/^(aarch64|x86_64)-[a-z0-9_]+-linux-(gnu|musl)$/);
  if (triple?.[1] === (arch === "arm64" ? "aarch64" : "x86_64")) {
    const abi = triple[2];
    return { suffix: `linux-${arch}-${abi}`, libc: abi === "gnu" ? "glibc" : "musl" };
  }

  const report = (readReport ? readReport() : process.report?.getReport()) as {
    header?: { glibcVersionRuntime?: string };
    sharedObjects?: string[];
  } | undefined;
  if (report?.header?.glibcVersionRuntime) return { suffix: `linux-${arch}-gnu`, libc: "glibc" };
  if (report?.sharedObjects?.some((name) => /(?:ld-musl-|libc\.musl-)/.test(name))
      || (!readReport && process.versions.bun && hasMappedMusl(arch))) {
    return { suffix: `linux-${arch}-musl`, libc: "musl" };
  }
  throw new Error(`cannot determine Linux libc for the Vivid native addon (${arch})`);
}
