/** Opens a release page without letting a stale reply change a newer operation. */
export async function openUpdatePage(
  open: () => Promise<void>,
  isCurrent: () => boolean,
  clearError: () => void,
  showError: (message: string) => void,
): Promise<void> {
  try {
    await open();
    if (isCurrent()) clearError();
  } catch (error) {
    if (isCurrent()) showError(String(error));
  }
}
