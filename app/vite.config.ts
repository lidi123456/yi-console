import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { defineConfig, type Plugin } from 'vite';
import react from '@vitejs/plugin-react';

const __dirname = path.dirname(fileURLToPath(import.meta.url));

// Strip legacy .woff and .ttf fallbacks from KaTeX CSS so only modern .woff2 math fonts are bundled (~280 KB vs ~2 MB)
function katexWoff2Only(): Plugin {
  return {
    name: 'katex-woff2-only',
    enforce: 'pre',
    transform(code, id) {
      const cleanId = id.split('?')[0];
      if (!/[\\/]katex[\\/]dist[\\/]katex(\.min)?\.css$/.test(cleanId)) return null;
      return code.replace(/,\s*url\([^)]+\.(?:woff|ttf)\)\s*format\([^)]+\)/g, '');
    },
  };
}

// Copy Excalidraw's offline core fonts (~430 KB, skipping the 12.4 MB Xiaolai CJK subset since CJK falls back to system fonts)
// so Excalidraw renders 100% locally under strict `font-src 'self' data:` CSP without hitting external CDNs.
function excalidrawCoreAssets(): Plugin {
  const srcFonts = path.resolve(__dirname, 'node_modules/@excalidraw/excalidraw/dist/prod/fonts');
  const skipDirs = new Set(['Xiaolai']);

  function copyRecursive(fromDir: string, toDir: string) {
    if (!fs.existsSync(fromDir)) return;
    fs.mkdirSync(toDir, { recursive: true });
    for (const entry of fs.readdirSync(fromDir, { withFileTypes: true })) {
      if (skipDirs.has(entry.name)) continue;
      const src = path.join(fromDir, entry.name);
      const dst = path.join(toDir, entry.name);
      if (entry.isDirectory()) {
        copyRecursive(src, dst);
      } else if (entry.isFile()) {
        fs.copyFileSync(src, dst);
      }
    }
  }

  return {
    name: 'excalidraw-core-assets',
    enforce: 'pre',
    transform(code, id) {
      const cleanId = id.split('?')[0];
      if (!/[\\/]@excalidraw[\\/]excalidraw[\\/]dist[\\/]prod[\\/].*\.js$/.test(cleanId)) return null;
      let next = code;
      // Treat omitted Xiaolai CJK subsets as local system font fallback so zero 404 / FontFace errors occur
      next = next.replace(/["']\.\/fonts\/Xiaolai\/[^"']+["']/g, '"local:"');
      next = next.replace(
        /(\[\w+\.Xiaolai\]:\{metrics:\{[^}]+\},fallback:!0)\}/g,
        '$1,local:!0}',
      );
      // Only append esm.sh fallback URL when EXCALIDRAW_ASSET_PATH was not configured
      next = next.replace(
        /(\b\w+)\.push\(new URL\((\w+),(\w+)\.ASSETS_FALLBACK_URL\)\)/g,
        '($1.length||$1.push(new URL($2,$3.ASSETS_FALLBACK_URL)))',
      );
      return next === code ? null : next;
    },
    configureServer(server) {
      server.middlewares.use('/excalidraw-assets/fonts/', (req, res, next) => {
        const cleanUrl = (req.url ?? '').split('?')[0];
        const decoded = decodeURIComponent(cleanUrl).replace(/^\/+/, '');
        const resolved = path.resolve(srcFonts, decoded);
        if (!resolved.startsWith(srcFonts + path.sep) || !fs.existsSync(resolved) || !fs.statSync(resolved).isFile()) {
          next();
          return;
        }
        if (resolved.endsWith('.woff2')) res.setHeader('Content-Type', 'font/woff2');
        else if (resolved.endsWith('.css')) res.setHeader('Content-Type', 'text/css; charset=utf-8');
        fs.createReadStream(resolved).pipe(res);
      });
    },
    writeBundle(options) {
      const outDir = options.dir ? path.resolve(options.dir) : path.resolve(__dirname, 'dist');
      copyRecursive(srcFonts, path.join(outDir, 'excalidraw-assets', 'fonts'));
    },
  };
}

// Copy PDF.js offline runtime (`pdf.mjs`, `pdf.worker.mjs`), CJK CMaps, and standard fonts into
// `/pdfjs-assets/` so `_pdf-shell/viewer.html` renders PDFs (including CJK) 100% offline with zero CDN calls.
function pdfjsCoreAssets(): Plugin {
  const pkgRoot = path.resolve(__dirname, 'node_modules/pdfjs-dist');
  const legacyBuild = path.join(pkgRoot, 'legacy/build');
  const cmapsDir = path.join(pkgRoot, 'cmaps');
  const fontsDir = path.join(pkgRoot, 'standard_fonts');

  function copyRecursive(fromDir: string, toDir: string) {
    if (!fs.existsSync(fromDir)) return;
    fs.mkdirSync(toDir, { recursive: true });
    for (const entry of fs.readdirSync(fromDir, { withFileTypes: true })) {
      const src = path.join(fromDir, entry.name);
      const dst = path.join(toDir, entry.name);
      if (entry.isDirectory()) {
        copyRecursive(src, dst);
      } else if (entry.isFile()) {
        fs.copyFileSync(src, dst);
      }
    }
  }

  return {
    name: 'pdfjs-core-assets',
    configureServer(server) {
      server.middlewares.use('/pdfjs-assets/', (req, res) => {
        const cleanUrl = (req.url ?? '').split('?')[0];
        let decoded: string;
        try {
          decoded = decodeURIComponent(cleanUrl).replace(/^\/+/, '');
        } catch {
          res.statusCode = 400;
          res.end('Bad request');
          return;
        }
        let target: string | null = null;
        let mime = 'application/octet-stream';
        if (decoded === 'pdf.mjs') {
          target = path.join(legacyBuild, 'pdf.min.mjs');
          mime = 'text/javascript; charset=utf-8';
        } else if (decoded === 'pdf.worker.mjs') {
          target = path.join(legacyBuild, 'pdf.worker.min.mjs');
          mime = 'text/javascript; charset=utf-8';
        } else if (decoded.startsWith('cmaps/')) {
          const rel = decoded.slice('cmaps/'.length);
          const candidate = path.resolve(cmapsDir, rel);
          if (candidate.startsWith(cmapsDir + path.sep)) target = candidate;
        } else if (decoded.startsWith('standard_fonts/')) {
          const rel = decoded.slice('standard_fonts/'.length);
          const candidate = path.resolve(fontsDir, rel);
          if (candidate.startsWith(fontsDir + path.sep)) target = candidate;
        }
        if (!target || !fs.existsSync(target) || !fs.statSync(target).isFile()) {
          res.statusCode = 404;
          res.setHeader('Content-Type', 'text/plain; charset=utf-8');
          res.end('Not found');
          return;
        }
        res.setHeader('Content-Type', mime);
        fs.createReadStream(target).pipe(res);
      });
    },
    writeBundle(options) {
      const outDir = options.dir ? path.resolve(options.dir) : path.resolve(__dirname, 'dist');
      const dstRoot = path.join(outDir, 'pdfjs-assets');
      fs.mkdirSync(dstRoot, { recursive: true });
      const pdfLib = path.join(legacyBuild, 'pdf.min.mjs');
      const pdfWorker = path.join(legacyBuild, 'pdf.worker.min.mjs');
      if (fs.existsSync(pdfLib)) fs.copyFileSync(pdfLib, path.join(dstRoot, 'pdf.mjs'));
      if (fs.existsSync(pdfWorker)) fs.copyFileSync(pdfWorker, path.join(dstRoot, 'pdf.worker.mjs'));
      copyRecursive(cmapsDir, path.join(dstRoot, 'cmaps'));
      copyRecursive(fontsDir, path.join(dstRoot, 'standard_fonts'));
    },
  };
}

// Core CodeMirror/Lezer runtime and its leaf dependencies; language grammars in
// `@codemirror/lang-*` and `@codemirror/legacy-modes/*` stay lazily split by `@codemirror/language-data`.
const CODEMIRROR_CORE_RE =
  /\/node_modules\/(?:@codemirror\/(?:autocomplete|commands|language|language-data|merge|search|state|streamparser|view)\/|@lezer\/(?:common|highlight|lr)\/|(?:style-mod|crelt|w3c-keyname|@marijn\/find-cluster-break)\/)/;

// Tiptap/ProseMirror runtime and its leaf dependencies (w3c-keyname lives in vendor-codemirror,
// giving a strictly acyclic vendor-tiptap -> vendor-codemirror edge; react/react-dom stay in index).
const TIPTAP_VENDOR_RE =
  /\/node_modules\/(?:@tiptap\/|prosemirror[^/]*\/|(?:orderedmap|rope-sequence|fast-equals|linkifyjs|use-sync-external-store)\/)/;

// Pure node_modules vendor chunking (never groups app source modules to avoid circular Rollup chunks).
function vendorManualChunks(id: string): string | undefined {
  const norm = id.replace(/\\/g, '/');
  if (!norm.includes('/node_modules/')) return undefined;
  if (CODEMIRROR_CORE_RE.test(norm)) return 'vendor-codemirror';
  if (TIPTAP_VENDOR_RE.test(norm)) return 'vendor-tiptap';
  if (norm.includes('/node_modules/@xterm/')) return 'vendor-xterm';
  return undefined;
}

// Fixed port during Tauri development; TAURI_DEV_HOST is for debugging on a real phone
const host = process.env.TAURI_DEV_HOST;

export default defineConfig({
  plugins: [react(), katexWoff2Only(), excalidrawCoreAssets(), pdfjsCoreAssets()],
  clearScreen: false,
  server: {
    port: 1420,
    strictPort: true,
    host: host || false,
    hmr: host ? { protocol: 'ws', host, port: 1421 } : undefined,
    watch: { ignored: ['**/src-tauri/**'] },
  },
  build: {
    target: 'es2021',
    chunkSizeWarningLimit: 1200,
    rollupOptions: {
      output: {
        manualChunks: vendorManualChunks,
      },
    },
  },
});
