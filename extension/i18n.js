// Browser-provided language, with English supplied by default_locale.
// This file is a classic script: no imports or top-level await.
const msg = (key, substitutions) => chrome.i18n.getMessage(key, substitutions);

function localize(root = document) {
  root.documentElement.lang = chrome.i18n.getUILanguage();
  root.querySelectorAll("[data-i18n]").forEach((el) => {
    el.textContent = msg(el.dataset.i18n);
  });
  root.querySelectorAll("[data-i18n-title]").forEach((el) => {
    el.title = msg(el.dataset.i18nTitle);
  });
  root.querySelectorAll("[data-i18n-placeholder]").forEach((el) => {
    el.placeholder = msg(el.dataset.i18nPlaceholder);
  });
  root.querySelectorAll("[data-i18n-aria-label]").forEach((el) => {
    el.setAttribute("aria-label", msg(el.dataset.i18nAriaLabel));
  });
}
