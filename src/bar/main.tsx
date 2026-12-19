import { createRoot } from "react-dom/client";
import "../shared/base.css";
import "./bar.css";
import { Bar } from "./Bar";

createRoot(document.getElementById("root")!).render(<Bar />);
