import { createRoot } from "react-dom/client";
import "./fonts/fonts.css";
import "@xterm/xterm/css/xterm.css";
import "./styles.css";
import { App } from "./App";
import { guardDrops } from "./files";

guardDrops();
createRoot(document.getElementById("root")!).render(<App />);
