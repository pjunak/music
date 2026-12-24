import { beforeEach, expect, it, vi } from "vitest";

/** What one page load of this browser sees. */
async function loadPage() {
  vi.resetModules();
  return (await import("@/core/uiStore")).useUiStore;
}

beforeEach(() => {
  localStorage.clear();
});

it("keeps a new browser's identity across page loads without a settings change", async () => {
  const first = (await loadPage()).getState().clientId;
  expect((await loadPage()).getState().clientId).toBe(first);
});

it("keeps saved settings and identity as they are", async () => {
  const page = await loadPage();
  page.getState().setDeviceName("Kitchen");
  const saved = localStorage.getItem("music-ui");
  const { clientId, deviceName } = (await loadPage()).getState();
  expect({ clientId, deviceName }).toEqual({ clientId: page.getState().clientId, deviceName: "Kitchen" });
  expect(localStorage.getItem("music-ui")).toBe(saved);
});

it("still loads when the browser refuses to store anything", async () => {
  const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
  const refuse = vi.spyOn(localStorage, "setItem").mockImplementation(() => {
    throw new DOMException("full", "QuotaExceededError");
  });
  try {
    expect((await loadPage()).getState().clientId).not.toBe("");
    expect(warn).toHaveBeenCalledOnce();
  } finally {
    refuse.mockRestore();
    warn.mockRestore();
  }
});
