// Exports with names and getters that need care when they become named exports.
Object.defineProperty(exports, "broken", {
  enumerable: true,
  get() {
    throw new Error("the getter ran");
  },
});
exports.intact = 1;
exports["\u00e9"] = "Latin-1";
exports["\u4e2d"] = "CJK";
exports["a\0b"] = "NUL";
exports["\ud800"] = "lone surrogate";
exports["\ud801"] = "another lone surrogate";
exports[0] = "index";
