import { createRoot } from "react-dom/client";
import "@fontsource-variable/inter-tight/index.css";
import "@xterm/xterm/css/xterm.css";
import "./styles.css";
import { App } from "./App";

createRoot(document.getElementById("root")!).render(<App />);
