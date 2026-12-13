import { defineConfig } from 'vite'
import { svelte } from '@sveltejs/vite-plugin-svelte'

// `npm run build` writes ../ui, which rust-embed compiles into sm-web.
// `npm run dev` serves on :5173 and sends /api to a running server
// (cargo run -p sm-web --example mock_server).
const backend = process.env.SM_BACKEND ?? 'http://127.0.0.1:5055'

export default defineConfig({
  plugins: [svelte()],
  build: {
    outDir: '../ui',
    emptyOutDir: true,
    target: 'es2022',
    sourcemap: false,
    assetsInlineLimit: 2048,
  },
  server: {
    port: 5173,
    proxy: { '/api': { target: backend, ws: true, changeOrigin: true } },
  },
})
