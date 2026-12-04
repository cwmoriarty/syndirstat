/**
 * Cloudflare Worker for Synology DSM Package Center repository on cpan.zip
 *
 * Intercepts HTTP POST/GET catalog queries from Synology DSM Package Center,
 * fetches the live packages.json manifest from GitHub with edge caching (zero
 * checksum drift on new releases), and passes all static assets (SPKs, icons, HTML)
 * directly through to GitHub Pages.
 */

const LIVE_CATALOG_URL =
  "https://raw.githubusercontent.com/cwmoriarty/cwmoriarty/main/packages.json";

const FALLBACK_CATALOG = {
  packages: [
    {
      package: "syn-dirstat",
      version: "2.0.0-0001",
      dname: "SynDirStat",
      name: "SynDirStat",
      desc: "Storage visualizer and Btrfs duplicate finder for Synology DSM 7. Scans volumes into cushion treemaps, tracks DSM bloat, finds duplicate files and folders with LBA-sorted reads, and reclaims space via Btrfs reflink or #recycle.",
      link: "https://cpan.zip/packages/syndirstat/syn-dirstat-all-2.0.0.spk",
      md5: "c67a32b5524fc22f72a008de830897d2",
      size: 6830080,
      thumbnail: [
        "https://cpan.zip/packages/syndirstat/icon_72.png",
        "https://cpan.zip/packages/syndirstat/icon_256.png"
      ],
      thumbnail_retina: [
        "https://cpan.zip/packages/syndirstat/icon_256.png"
      ],
      qinst: true,
      qupgrade: true,
      qstart: true,
      startable: "yes",
      type: 0,
      category: "Utilities",
      beta: false,
      deppkgs: null,
      conflictpkgs: null,
      depsers: null,
      maintainer: "cwmoriarty",
      maintainer_url: "https://github.com/cwmoriarty",
      distributor: "cwmoriarty",
      distributor_url: "https://cpan.zip/",
      snapshot: []
    }
  ]
};

export default {
  async fetch(request) {
    const url = new URL(request.url);

    if (request.method === "OPTIONS") {
      return new Response(null, {
        status: 204,
        headers: {
          "Access-Control-Allow-Origin": "*",
          "Access-Control-Allow-Methods": "GET, POST, OPTIONS",
          "Access-Control-Allow-Headers": "*"
        }
      });
    }

    const isCatalogPath =
      url.pathname === "/" ||
      url.pathname === "/packages.json" ||
      url.pathname === "/repository/packages.json" ||
      url.pathname === "/repository/package-index";

    if (
      isCatalogPath &&
      (request.method === "POST" ||
        request.headers.get("accept")?.includes("application/json") ||
        url.pathname.endsWith(".json"))
    ) {
      let bodyText = "";
      try {
        const upstream = await fetch(LIVE_CATALOG_URL, {
          cf: { cacheTtl: 120, cacheEverything: true }
        });
        if (upstream.ok) {
          const parsed = await upstream.json();
          if (parsed && Array.isArray(parsed.packages)) {
            bodyText = JSON.stringify(parsed);
          }
        }
      } catch {
        // Fall back to embedded catalog
      }

      if (!bodyText) {
        bodyText = JSON.stringify(FALLBACK_CATALOG);
      }

      return new Response(bodyText, {
        status: 200,
        headers: {
          "Content-Type": "application/json; charset=utf-8",
          "Access-Control-Allow-Origin": "*",
          "Access-Control-Allow-Methods": "GET, POST, OPTIONS",
          "Access-Control-Allow-Headers": "*",
          "Cache-Control": "public, max-age=120"
        }
      });
    }

    // Pass all other requests (HTML landing page, SPKs, icons) through to GitHub Pages
    return fetch(request);
  }
};
