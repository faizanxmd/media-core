import { svelte } from '@sveltejs/vite-plugin-svelte';
import { defineConfig } from 'vite';

// The server carries what `npm run build` leaves in `dist` and hands it out at / and /web
// (server/src/doors/web_page.rs), so the files keep the same names from build to build.
export default defineConfig({
  base: '/web/',
  plugins: [svelte()],
  build: {
    assetsInlineLimit: 0,
    modulePreload: false,
    rolldownOptions: {
      output: { entryFileNames: 'app.js', assetFileNames: '[name][extname]' },
    },
  },
  // `npm run dev` asks a real server for the library: MEDIA_CORE=http://127.0.0.1:8790
  server: { proxy: { '/api': process.env.MEDIA_CORE ?? 'http://127.0.0.1:8790' } },
});
