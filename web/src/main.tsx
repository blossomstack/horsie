import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import "./index.css";
import { App } from "./App";
import { initFontSize } from "./state/fontSize";
import { installChunkReloadHandler } from "./utils/chunkReload";

installChunkReloadHandler();
// Before the first render: #root stays empty until then, so nothing paints at the wrong size.
initFontSize();

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <App />
  </StrictMode>,
);
