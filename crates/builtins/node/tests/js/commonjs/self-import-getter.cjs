// Each read of `self` imports this module again while the import's facade reads the exports.
let reads = 0;
Object.defineProperty(exports, "self", {
  enumerable: true,
  get() {
    reads += 1;
    import("./self-import-getter.cjs").catch(() => {});
    return reads;
  },
});
