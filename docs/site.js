"use strict";

const root = document.documentElement;
const systemTheme = window.matchMedia("(prefers-color-scheme: light)");
const themeButton = document.querySelector(".theme-toggle");

function updateThemeLabel() {
  const light = root.dataset.theme
    ? root.dataset.theme === "light"
    : systemTheme.matches;
  themeButton.setAttribute("aria-label", `Switch to ${light ? "dark" : "light"} theme`);
  themeButton.title = light ? "Dark theme" : "Light theme";
}

if (themeButton) {
  themeButton.hidden = false;
  updateThemeLabel();
  themeButton.addEventListener("click", () => {
    const light = root.dataset.theme
      ? root.dataset.theme === "light"
      : systemTheme.matches;
    root.dataset.theme = light ? "dark" : "light";
    updateThemeLabel();
  });
  systemTheme.addEventListener("change", updateThemeLabel);
}

const status = document.getElementById("status");
let statusTimeout;

function announce(message) {
  clearTimeout(statusTimeout);
  status.textContent = message;
  statusTimeout = setTimeout(() => { status.textContent = ""; }, 7000);
}

for (const button of document.querySelectorAll("[data-copy]")) {
  button.hidden = false;
  button.addEventListener("click", async () => {
    const command = document.getElementById(button.dataset.copy);
    if (!command) {
      announce("Command not found. Reload the page and try again.");
      return;
    }
    if (!navigator.clipboard?.writeText) {
      announce("Clipboard is unavailable here. Select the command and copy it manually.");
      return;
    }
    try {
      await navigator.clipboard.writeText(command.textContent);
      announce("Command copied. Run it from your local source directory.");
    } catch (error) {
      console.error("Could not copy the agentdeck command:", error);
      announce("Could not access the clipboard. Select the command and copy it manually.");
    }
  });
}

for (const button of document.querySelectorAll(".agent-select")) {
  button.addEventListener("click", () => {
    for (const panel of document.querySelectorAll(".terminal-panel")) {
      panel.classList.toggle("active", panel.dataset.agent === button.dataset.agent);
    }
    for (const agentButton of document.querySelectorAll(".agent-select")) {
      agentButton.setAttribute("aria-pressed", String(agentButton === button));
    }
    document.getElementById("preview-selection").textContent = `Selected: ${button.dataset.agent}`;
  });
}
