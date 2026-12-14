/**
 * Shortens every URL in a message to its scheme and host (P3-17): provider URLs carry user names,
 * passwords and tokens in their path or query, and an error shown on screen or logged must not.
 */
export function scrubMessage(text: string): string {
  return text.replace(/\b([a-z][a-z0-9+.-]*):\/\/([^\s"'<>/?#]+)[^\s"'<>]*/gi, (_m, scheme: string, authority: string) => {
    const host = authority.includes("@") ? authority.slice(authority.lastIndexOf("@") + 1) : authority;
    return `${scheme}://${host}/…`;
  });
}

/** A readable, scrubbed message for any thrown value. */
export function errorMessage(err: unknown): string {
  if (err == null) return "Unknown error";
  const raw = err instanceof Error ? err.message : typeof err === "string" ? err : JSON.stringify(err) ?? String(err);
  return scrubMessage(raw || "Unknown error");
}
