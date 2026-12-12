// Single source for the dev server port. Imported by vite.config.js and
// scripts/dev-server.mjs. src-tauri/tauri.conf.json `build.devUrl` is JSON and
// cannot import this: keep it in sync by hand (http://127.0.0.1:<DEV_PORT>).
export const DEV_PORT = 19131;
