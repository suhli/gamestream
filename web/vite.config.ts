import { defineConfig, type Plugin } from 'vite';
import { svelte } from '@sveltejs/vite-plugin-svelte';
import tailwindcss from '@tailwindcss/vite';
import { gzipSync } from 'node:zlib';
import { readdirSync, readFileSync, statSync, writeFileSync } from 'node:fs';
import { join, relative } from 'node:path';

/**
 * Pre-compresses built static assets with gzip level 9 so embedded RV1106 CPU
 * never performs runtime HTTP compression, and logs a clear bundle size audit.
 */
function precompressAndAuditPlugin(): Plugin {
  return {
    name: 'gamestream-precompress-audit',
    apply: 'build',
    closeBundle() {
      const distDir = join(process.cwd(), 'dist');
      const compressible = /\.(html|js|mjs|css|svg|json|txt)$/i;
      let totalRaw = 0;
      let totalGz = 0;
      let initialRaw = 0;
      let initialGz = 0;
      const rows: Array<{ file: string; raw: number; gz: number; initial: boolean }> = [];

      const walk = (dir: string) => {
        for (const name of readdirSync(dir)) {
          const full = join(dir, name);
          const st = statSync(full);
          if (st.isDirectory()) {
            walk(full);
            continue;
          }
          if (name.endsWith('.gz') || name.endsWith('.map')) continue;
          const rel = relative(distDir, full).replace(/\\/g, '/');
          const buf = readFileSync(full);
          totalRaw += buf.length;
          let gzLen = buf.length;
          if (compressible.test(name)) {
            const gz = gzipSync(buf, { level: 9 });
            writeFileSync(`${full}.gz`, gz);
            gzLen = gz.length;
          }
          totalGz += gzLen;
          // Initial shell consists of index.html, main entry index-*.js, and main stylesheet
          const isInitial =
            rel === 'index.html' ||
            /^assets\/index-[^/]+\.(js|css)$/.test(rel);
          if (isInitial) {
            initialRaw += buf.length;
            initialGz += gzLen;
          }
          rows.push({ file: rel, raw: buf.length, gz: gzLen, initial: isInitial });
        }
      };

      walk(distDir);
      rows.sort((a, b) => b.gz - a.gz);
      const kb = (n: number) => `${(n / 1024).toFixed(2)} KiB`;
      console.log('\n[GameStream Web Console] Build & Gzip Audit:');
      for (const r of rows) {
        const tag = r.initial ? ' [initial]' : '';
        console.log(`  ${r.file.padEnd(42)} raw ${kb(r.raw).padStart(10)} | gz ${kb(r.gz).padStart(10)}${tag}`);
      }
      console.log(`  ${'Initial shell total'.padEnd(42)} raw ${kb(initialRaw).padStart(10)} | gz ${kb(initialGz).padStart(10)} (target <= 100 KiB)`);
      console.log(`  ${'All static assets total'.padEnd(42)} raw ${kb(totalRaw).padStart(10)} | gz ${kb(totalGz).padStart(10)} (target <= 500 KiB)\n`);
    },
  };
}

export default defineConfig({
  plugins: [tailwindcss(), svelte(), precompressAndAuditPlugin()],
  server: {
    port: 5173,
    proxy: {
      '/api': {
        target: process.env.VITE_API_TARGET || 'http://127.0.0.1:8080',
        changeOrigin: true,
        ws: true,
      },
    },
  },
  build: {
    target: 'es2022',
    sourcemap: false,
    cssCodeSplit: true,
    minify: 'esbuild',
    rollupOptions: {
      output: {
        manualChunks(id) {
          if (id.includes('node_modules/uplot')) return 'vendor-uplot';
          return undefined;
        },
      },
    },
  },
});
