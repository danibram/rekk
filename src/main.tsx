import React from "react";
import ReactDOM from "react-dom/client";
import App from "./App";
import PermissionGuide from "./PermissionGuide";

const isGuide = new URLSearchParams(window.location.search).has("permissions");

ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
  <React.StrictMode>
    {isGuide ? <PermissionGuide /> : <App />}
  </React.StrictMode>,
);
