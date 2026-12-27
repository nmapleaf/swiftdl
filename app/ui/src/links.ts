// Pure helpers shared between the main window, download window, and unit tests.

export const MAX_PASTED_LINKS = 500;
const SCHEMES = ["http://", "https://", "ftp://", "magnet:?"] as const;

function normalizeLink(token: string): string | null {
  const lower = token.toLowerCase();
  for (const scheme of SCHEMES) {
    if (lower.startsWith(scheme) && token.length > scheme.length) {
      return `${scheme}${token.slice(scheme.length)}`;
    }
  }
  return null;
}

export const firstUrl = (text: string | null | undefined): string | undefined =>
  (text || "").split(/\s+/).find((s) => normalizeLink(s) !== null);

export interface ExpandedLinks {
  urls: string[];
  expanded: boolean;
}

function parseExactSafeInt(raw: string): number | null {
  const n = Number(raw);
  if (!Number.isSafeInteger(n) || n < 0) return null;
  const canonical = raw.replace(/^0+(?=\d)/, "");
  return String(n) === canonical ? n : null;
}

/** Expands pasted links and `[01-50]` patterns, matching `batch::expand_links`. */
export function expandPastedLinks(text: string): ExpandedLinks {
  const urls: string[] = [];
  const seen = new Set<string>();
  let expanded = false;
  const push = (u: string): boolean => {
    if (urls.length >= MAX_PASTED_LINKS) return false;
    if (!seen.has(u)) {
      seen.add(u);
      urls.push(u);
    }
    return urls.length < MAX_PASTED_LINKS;
  };
  for (const raw of (text || "").split(/\s+/)) {
    if (urls.length >= MAX_PASTED_LINKS) break;
    const token = normalizeLink(raw.trim());
    if (!token) continue;
    // Brackets in a magnet link are part of its name, not a pattern.
    const m = token.startsWith("magnet:") ? null : token.match(/\[(\d+)-(\d+)\]/);
    if (m) {
      const a = parseExactSafeInt(m[1]);
      const b = parseExactSafeInt(m[2]);
      const width = m[1].length > 1 && m[1].startsWith("0") ? m[1].length : 0;
      if (a !== null && b !== null && b >= a && b - a < MAX_PASTED_LINKS) {
        expanded = true;
        for (let i = a; i <= b; i++) {
          const item = width ? String(i).padStart(width, "0") : String(i);
          if (!push(token.replace(m[0], item))) break;
        }
        continue;
      }
    }
    push(token);
  }
  return { urls, expanded };
}

export function urlDisplayName(url: string): string {
  if (/^magnet:\?/i.test(url)) {
    try {
      const dn = new URLSearchParams(url.slice(url.indexOf("?") + 1)).get("dn")?.trim();
      if (dn) return dn;
    } catch {}
    return url;
  }
  try {
    const seg = decodeURIComponent(new URL(url).pathname.split("/").filter(Boolean).pop() || "");
    if (seg) return seg;
  } catch {}
  return url;
}

export const safeName = (s: string, fallback = "video"): string =>
  s
    .replace(/[<>:"/\\|?*\u0000-\u001f]+/g, " ")
    .replace(/\s+/g, " ")
    .trim()
    .slice(0, 150)
    .replace(/[. ]+$/, "") || fallback;

// The whole file name. Only the title is shortened, never the extension: ffmpeg
// picks the output format from it, so a name cut mid-extension can't be joined (#44).
// Require at least one letter in the extension so numeric suffixes like `Report.2026`
// or `Ep.01` are not mistaken for container extensions.
export const safeFileName = (s: string, ext: string): string => {
  const [, stem, own] = s.trim().match(/^(.*)\.((?=.*[a-z])[a-z0-9]{2,4})$/i) || [null, s, ext];
  return `${safeName(stem!)}.${own}`;
};
