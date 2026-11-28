import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'

// crates/ad-server's port (start it with --dev so it accepts this dev server's origin).
const backend = `http://127.0.0.1:${process.env.AGENT_DESK_PI_PORT ?? 47160}`

export default defineConfig({
  root: __dirname,
  plugins: [react()],
  server: {
    host: '127.0.0.1',
    port: 5173,
    strictPort: true,
    proxy: {
      '/ws': { target: backend, ws: true, changeOrigin: true },
      '/attachments': { target: backend, changeOrigin: true },
      '/local-image': { target: backend, changeOrigin: true },
      '/api/auth': { target: backend, changeOrigin: true },
    },
  },
  build: {
    outDir: 'dist',
    emptyOutDir: true,
    chunkSizeWarningLimit: 900,
  },
})
