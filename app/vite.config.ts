import { defineConfig, type Plugin } from 'vite';
import react from '@vitejs/plugin-react';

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

// Fixed port during Tauri development; TAURI_DEV_HOST is for debugging on a real phone
const host = process.env.TAURI_DEV_HOST;

export default defineConfig({
  plugins: [react(), katexWoff2Only()],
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
  },
});
