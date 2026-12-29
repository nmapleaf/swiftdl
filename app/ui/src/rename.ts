// Pure helpers for the rename flow, shared with unit tests.

export function renameNameError(raw: string): string | null {
  const formatChar = /[\u00ad\u061c\u180e\u200b-\u200f\u202a-\u202e\u2060-\u206f\ufeff]/.test(raw);
  const name = raw.trim();
  if (!name) return "File name is empty";
  const stem = name.split(".")[0].trimEnd().toUpperCase();
  const reserved = /^(CON|PRN|AUX|NUL|COM[1-9¹²³]|LPT[1-9¹²³])$/.test(stem);
  const invalid = formatChar || /[\/\\<>:"|?*\u0000-\u001f\u007f-\u009f]/.test(name);
  if (name === "." || name === ".." || name.endsWith(".") || reserved || invalid) {
    return "That name can't be used";
  }
  return null;
}

export function renameShortcutTarget<T extends { id: number; status: string }>(
  menuOpen: boolean,
  menuContext: { kind: string; item?: T } | null,
  chosenItems: T[],
  items: T[],
): T | null {
  const live = (candidate: T | undefined): T | null => {
    if (!candidate) return null;
    const current = items.find((i) => i.id === candidate.id);
    return current && current.status === "completed" ? current : null;
  };
  if (menuOpen) {
    if (menuContext?.kind !== "item") return null;
    return live(menuContext.item);
  }
  return chosenItems.length === 1 ? live(chosenItems[0]) : null;
}

export function resolveRenamableItem<T extends { id: number; status: string }>(
  items: T[],
  id: number,
): T | null {
  const latest = items.find((i) => i.id === id);
  return latest && latest.status === "completed" ? latest : null;
}

export function shouldResetRenameOnClose(dialogOpen: boolean): boolean {
  return !dialogOpen;
}

export function replaceRenamedItem<T extends { id: number }>(items: T[], updated: T): boolean {
  const at = items.findIndex((i) => i.id === updated.id);
  if (at < 0) return false;
  items[at] = updated;
  return true;
}
