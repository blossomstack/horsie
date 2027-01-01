# Web UI demo video

`walkthrough.spec.ts` records a ~30 s walkthrough of the Web UI (Spaces → Comms → an
interactive Page → Kanban) at 1920×1080, in light and dark mode. It runs against the same
isolated, seeded `horsie-server` as the E2E suite (`../global-setup.ts`: offline Demo provider,
throwaway HOME, random token), signs in through the API so the token never shows on screen,
and draws a pointer because Playwright's video doesn't. It is not part of `npm run e2e`.

```bash
./scripts/build-web.sh
cargo +1.100.0 build -p horsie-server --bin horsie-server
cd web
npm run demo:record   # add -- --project=light for one take; HORSIE_SERVER_BIN overrides the binary

# WebM → MP4 (H.264, 30 fps), skipping the blank first frames
ffmpeg -ss 0.3 -i e2e-results/demo/walkthrough-web-UI-walkthrough-light/video.webm \
  -c:v libx264 -preset slow -crf 18 -pix_fmt yuv420p -r 30 -movflags +faststart -an \
  /tmp/horsie-demo.mp4
```
