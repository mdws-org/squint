// Moves the divider of the photo comparison. Without this script the divider stays at the middle.
for (const stage of document.querySelectorAll(".compare-stage")) {
  const range = stage.querySelector('input[type="range"]');
  const set = () => {
    stage.style.setProperty("--p", range.value / 100);
    range.setAttribute("aria-valuetext", `${Math.round(range.value)} percent with the color profile kept`);
  };
  range.addEventListener("input", set);
  set();
}
