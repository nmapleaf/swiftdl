import assert from "node:assert/strict";
import test from "node:test";
import { MAX_PASTED_LINKS, expandPastedLinks, firstUrl, safeFileName, safeName, urlDisplayName } from "./links.js";

test("firstUrl recognizes http, https, ftp, and magnet links", () => {
  assert.equal(firstUrl("ftp://files.example.com/a.iso"), "ftp://files.example.com/a.iso");
  assert.equal(firstUrl("FTP://files.example.com/a.iso"), "FTP://files.example.com/a.iso");
  assert.equal(firstUrl("https://example.com/a.zip"), "https://example.com/a.zip");
  assert.equal(
    firstUrl("magnet:?xt=urn:btih:dd8255ecdc7ca55fb0bbf81323d87062db1f6d1c&dn=Show[01-12]"),
    "magnet:?xt=urn:btih:dd8255ecdc7ca55fb0bbf81323d87062db1f6d1c&dn=Show[01-12]",
  );
  assert.equal(firstUrl("ftp:// file:///etc/passwd javascript:alert(1)"), undefined);
});

test("expandPastedLinks handles single magnet with brackets, ftp, case deduplication, and 500 cap", () => {
  const magnet = "magnet:?xt=urn:btih:dd8255ecdc7ca55fb0bbf81323d87062db1f6d1c&dn=Show[01-12]";
  assert.deepEqual(expandPastedLinks(magnet), { urls: [magnet], expanded: false });

  assert.deepEqual(expandPastedLinks("HTTPS://a.example/1 https://a.example/1"), {
    urls: ["https://a.example/1"],
    expanded: false,
  });

  assert.deepEqual(expandPastedLinks("ftp://b.example/p[01-03].iso"), {
    urls: ["ftp://b.example/p01.iso", "ftp://b.example/p02.iso", "ftp://b.example/p03.iso"],
    expanded: true,
  });

  // Unexpanded out-of-range or unsafe integer patterns stay literal with expanded=false.
  assert.deepEqual(expandPastedLinks("https://x/a[1-9999].zip"), {
    urls: ["https://x/a[1-9999].zip"],
    expanded: false,
  });
  const huge = "https://x/a[99999999999999999999-99999999999999999999].zip";
  assert.deepEqual(expandPastedLinks(huge), { urls: [huge], expanded: false });

  // Total cap across multiple patterns matches backend MAX_LINKS (500).
  const capped = expandPastedLinks("https://x/a[1-300].zip https://x/b[1-300].zip");
  assert.equal(capped.expanded, true);
  assert.equal(capped.urls.length, MAX_PASTED_LINKS);
  assert.equal(capped.urls[0], "https://x/a1.zip");
  assert.equal(capped.urls[299], "https://x/a300.zip");
  assert.equal(capped.urls[300], "https://x/b1.zip");
  assert.equal(capped.urls[499], "https://x/b200.zip");
});

test("urlDisplayName extracts magnet dn and decoded URL file names", () => {
  assert.equal(
    urlDisplayName("magnet:?xt=urn:btih:abc&dn=Blender+Open+Movies+%5B01-12%5D"),
    "Blender Open Movies [01-12]",
  );
  assert.equal(urlDisplayName("magnet:?xt=urn:btih:abc"), "magnet:?xt=urn:btih:abc");
  assert.equal(urlDisplayName("ftp://files.example.com/pub/My%20File.zip"), "My File.zip");
});

test("safeFileName keeps real extensions, trims trailing dots/spaces after slicing, and ignores numeric suffixes", () => {
  assert.equal(safeFileName(`${"A".repeat(200)}.mp4`, "mp4"), `${"A".repeat(150)}.mp4`);
  assert.equal(safeFileName(`${"B".repeat(200)}.mkv`, "mp4"), `${"B".repeat(150)}.mkv`);
  assert.equal(safeFileName(`${"C".repeat(200)}`, "m4a"), `${"C".repeat(150)}.m4a`);
  assert.equal(safeFileName("   \t  ", "mp4"), "video.mp4");
  assert.equal(safeFileName(".mp4", "mp4"), "video.mp4");
  // Numeric suffixes must not masquerade as container extensions.
  assert.equal(safeFileName("Report.2026", "mp4"), "Report.2026.mp4");
  assert.equal(safeFileName("Ep.01", "mp4"), "Ep.01.mp4");
  // Trailing dot or space right at the 150-char cut point is stripped cleanly.
  assert.equal(safeFileName(`${"a".repeat(149)} .mp4`, "mp4"), `${"a".repeat(149)}.mp4`);
  assert.equal(safeFileName(`${"a".repeat(149)}..mp4`, "mp4"), `${"a".repeat(149)}.mp4`);
  assert.equal(safeName("   ", "download"), "download");
});
