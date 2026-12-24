// The web view can reload the page, which would lose the recording target and the region.

export function isReloadKey(event: KeyboardEvent) {
  return event.key === "F5" || event.key === "BrowserRefresh" ||
    (event.ctrlKey && !event.altKey && (event.key.toLowerCase() === "r" || event.code === "KeyR"));
}

// The menus of text fields and of selected text have no reload entry and stay available.
export function blockReloadMenu(event: MouseEvent) {
  const inTextField = event.target instanceof Element &&
    event.target.matches('input:is([type="text"], [type="number"]):enabled');
  const textSelected = getSelection()?.isCollapsed === false;
  if (!inTextField && !textSelected) event.preventDefault();
}
