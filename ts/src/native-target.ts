/** The npm constraint and package suffix for the running native ABI. */
export function nativeTarget(
  platform: string = process.platform,
  arch: string = process.arch,
  readReport: () => unknown = () => process.report?.getReport(),
): { suffix: string; libc?: "glibc" | "musl" } {
  if (!["darwin", "linux", "win32"].includes(platform) || !["arm64", "x64"].includes(arch)) {
    throw new Error(`unsupported Vivid native addon target ${platform}-${arch}`);
  }
  if (platform !== "linux") return { suffix: `${platform}-${arch}` };

  const report = readReport() as {
    header?: { glibcVersionRuntime?: string };
    sharedObjects?: string[];
  } | undefined;
  if (report?.header?.glibcVersionRuntime) return { suffix: `linux-${arch}-gnu`, libc: "glibc" };
  if (report?.sharedObjects?.some((name) => /(?:ld-musl-|libc\.musl-)/.test(name))) {
    return { suffix: `linux-${arch}-musl`, libc: "musl" };
  }
  throw new Error(`cannot determine Linux libc for the Vivid native addon (${arch})`);
}
