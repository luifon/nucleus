import { describe, expect, test } from "vitest";
import { batches, keyEvent, MAX_EVENTS, MAX_TEXT, modifiers, mouseButton, remaining, textEvents, toPage } from "./liveView";

const none = { altKey: false, ctrlKey: false, metaKey: false, shiftKey: false };

describe("toPage", () => {
  const page = { width: 1280, height: 800 };
  test("scales a point on the shown frame to the page's pixels", () => {
    // Shown at half size, no letterbox.
    const box = { left: 100, top: 50, width: 640, height: 400 };
    expect(toPage(100, 50, box, page)).toEqual({ x: 0, y: 0 });
    expect(toPage(420, 250, box, page)).toEqual({ x: 640, y: 400 });
    expect(toPage(740, 450, box, page)).toEqual({ x: 1280, y: 800 });
  });
  test("the letterbox bands and outside points are not on the page", () => {
    // A tall box: the frame is 640 × 400 centred vertically (100 px bands).
    const box = { left: 0, top: 0, width: 640, height: 600 };
    expect(toPage(10, 50, box, page)).toBeNull();
    expect(toPage(10, 550, box, page)).toBeNull();
    expect(toPage(320, 300, box, page)).toEqual({ x: 640, y: 400 });
    expect(toPage(-1, 300, box, page)).toBeNull();
    expect(toPage(1, 1, { left: 0, top: 0, width: 0, height: 0 }, page)).toBeNull();
  });
});

describe("keys", () => {
  test("a printable key types its character on the way down only", () => {
    expect(keyEvent({ key: "4", code: "Digit4", ...none }, "down")).toEqual({
      kind: "key",
      action: "down",
      key: "4",
      code: "Digit4",
      text: "4",
      modifiers: 0,
    });
    expect(keyEvent({ key: "4", code: "Digit4", ...none }, "up")).toMatchObject({ text: null });
    expect(keyEvent({ key: "A", code: "KeyA", ...none, shiftKey: true }, "down")).toMatchObject({ text: "A", modifiers: 8 });
  });
  test("shortcuts and named keys type nothing", () => {
    expect(keyEvent({ key: "v", code: "KeyV", ...none, ctrlKey: true }, "down")).toMatchObject({ text: null, modifiers: 2 });
    expect(keyEvent({ key: "Enter", code: "Enter", ...none }, "down")).toMatchObject({ key: "Enter", text: null });
    expect(keyEvent({ key: "Dead", code: "Quote", ...none }, "down")).toBeNull();
    expect(keyEvent({ key: "x".repeat(40), code: "", ...none }, "down")).toBeNull();
  });
  test("modifier bits and buttons", () => {
    expect(modifiers({ altKey: true, ctrlKey: true, metaKey: true, shiftKey: true })).toBe(15);
    expect([0, 1, 2, 3].map(mouseButton)).toEqual(["left", "middle", "right", null]);
  });
});

describe("text and batches", () => {
  test("pasted text loses control characters and is split at the limit", () => {
    expect(textEvents("12\n34\t")).toEqual([{ kind: "text", text: "1234" }]);
    const long = textEvents("x".repeat(MAX_TEXT + 5));
    expect(long.map((e) => (e.kind === "text" ? e.text.length : 0))).toEqual([MAX_TEXT, 5]);
    expect(textEvents("")).toEqual([]);
  });
  test("requests hold at most the broker's limit, in order", () => {
    const b = batches(Array.from({ length: MAX_EVENTS * 2 + 1 }, (_, i) => i));
    expect(b.map((x) => x.length)).toEqual([MAX_EVENTS, MAX_EVENTS, 1]);
    expect(b[2][0]).toBe(MAX_EVENTS * 2);
  });
  test("remaining time", () => {
    expect(remaining(888)).toBe("14 min");
    expect(remaining(45)).toBe("45 s");
  });
});
