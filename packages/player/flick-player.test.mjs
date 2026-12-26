// Run with node --test packages/player/flick-player.test.mjs
import assert from "node:assert/strict";
import test from "node:test";
import { FlickPlayer } from "./flick-player.js";

test("a decode error can recover before the first frame, but only once per source", async () => {
  let recoveries = 0;
  class Hls {
    static Events = { ERROR: "error" };
    static ErrorTypes = { MEDIA_ERROR: "media" };
    static isSupported() { return true; }
    on(_, handle) { this.error = handle; }
    attachMedia() {}
    loadSource() {}
    recoverMediaError() { recoveries++; }
  }
  const video = Object.assign(new EventTarget(), {
    getAttribute: () => null, removeAttribute() {}, error: { code: 3 },
  });
  const player = Object.assign(Object.create(FlickPlayer.prototype), {
    video, attempt: 0, options: { loadHls: async () => Hls }, clearMessage() {}, setSpinner() {},
  });
  const pending = player.load({ src: "/stream", hls: true, autoplay: false });
  await Promise.resolve();
  video.dispatchEvent(new Event("error"));
  assert.equal(recoveries, 1);
  player.hls.error("error", { type: "media", fatal: true, details: "decode failed again" });
  await assert.rejects(pending, /decode failed again/);
  assert.equal(recoveries, 1);
});

test("opening a menu focuses only the checked choice", () => {
  const focus = [];
  const button = { setAttribute() {}, getBoundingClientRect: () => ({ top: 0, left: 0, width: 40 }) };
  const player = {
    menu: {
      style: { setProperty() {} }, replaceChildren() {}, hidden: true, offsetWidth: 130,
      querySelector: (selector) => ({ focus: () => focus.push(selector) }),
    },
    root: { getBoundingClientRect: () => ({ left: 0, width: 480, bottom: 320 }) },
    showControls() {},
  };
  FlickPlayer.prototype.toggleMenu.call(player, button, () => []);
  assert.deepEqual(focus, ["[aria-checked=true]"]);
});
