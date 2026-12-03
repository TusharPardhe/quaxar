// quaxar dashboard: progressive enhancement only (the pages work without it).
document.addEventListener("click", (event) => {
  const button = event.target instanceof Element ? event.target.closest("[data-copy]") : null;
  if (!button) return;
  const source = document.getElementById(button.getAttribute("data-copy") || "");
  if (!source || !navigator.clipboard) return;
  navigator.clipboard.writeText(source.textContent || "").then(
    () => {
      button.textContent = "Copied";
    },
    () => {
      button.textContent = "Select and copy";
    },
  );
});
