import "@testing-library/jest-dom/vitest";

if (typeof window !== "undefined" && !("ResizeObserver" in window)) {
  class MockResizeObserver {
    observe() {}
    unobserve() {}
    disconnect() {}
  }
  // @ts-expect-error jsdom polyfill
  window.ResizeObserver = MockResizeObserver;
}
