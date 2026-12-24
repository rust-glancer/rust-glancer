export function envKey(key: string): string {
  return process.platform === "win32" ? key.toUpperCase() : key;
}

/** Merge overrides before starting a process. On Windows, keeping both Path and PATH
 * would let Node pick one by alphabetical order instead of using the override. */
export function mergeEnv(...sources: Record<string, unknown>[]): Record<string, string> {
  const result: Record<string, string> = {};
  for (const source of sources) {
    for (const [key, value] of Object.entries(source)) {
      // Ignore malformed values from user-editable settings and launch.json.
      if (typeof value === "string") result[envKey(key)] = value;
    }
  }
  return result;
}
