// The blue focus outline is for people using the keyboard. The app also gives
// buttons the focus by itself (so Enter answers a card), and the browser would
// draw the outline then too, coming and going with the window. So the outline
// of buttons only shows once keyboard input indicates navigation or a shortcut
// (see styles.css).
const root = document.documentElement;
const NAV_KEY = /^(Tab|Arrow|Home$|End$|Page)/;
const MODIFIERS = new Set(["Shift", "Control", "Alt", "Meta"]);
const TEXT_INPUT = 'input:not([type="checkbox"]):not([type="radio"]):not([type="button"]):not([type="submit"]):not([type="reset"]), textarea, [contenteditable]';
addEventListener("keydown", (e) => {
  const target = e.target as HTMLElement | null;
  const inTextInput = !!target?.closest?.(TEXT_INPUT);
  if (inTextInput) {
    if (NAV_KEY.test(e.key) || e.ctrlKey || e.metaKey || e.key === "Enter") root.dataset.keys = "";
  } else if (!MODIFIERS.has(e.key)) {
    root.dataset.keys = "";
  }
}, true);
addEventListener("pointerdown", () => { delete root.dataset.keys; }, true);
