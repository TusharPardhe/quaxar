// quaxar dashboard: progressive enhancement only (the pages work without it).
document.addEventListener("click", (event) => {
  const button = event.target instanceof Element ? event.target.closest("[data-copy]") : null;
  if (!button) return;
  const source = document.getElementById(button.getAttribute("data-copy") || "");
  const status = document.getElementById(button.getAttribute("data-copied") || "");
  if (!source) return;
  const report = (ok) => {
    button.textContent = ok ? "Copied" : "Copy";
    button.classList.toggle("is-copied", ok);
    if (status) status.textContent = ok ? "Token copied to the clipboard." : "Copy failed. Select the token and copy it by hand.";
    if (!ok) {
      const range = document.createRange();
      range.selectNodeContents(source);
      const sel = window.getSelection();
      if (sel) {
        sel.removeAllRanges();
        sel.addRange(range);
      }
    }
  };
  if (!navigator.clipboard) {
    report(false);
    return;
  }
  navigator.clipboard.writeText(source.textContent || "").then(
    () => report(true),
    () => report(false),
  );
});

// Close an open confirmation with Escape and return focus to its toggle.
document.addEventListener("keydown", (event) => {
  if (event.key !== "Escape") return;
  const open = event.target instanceof Element ? event.target.closest("details.confirm[open]") : null;
  if (!open) return;
  open.removeAttribute("open");
  const summary = open.querySelector("summary");
  if (summary) summary.focus();
});
