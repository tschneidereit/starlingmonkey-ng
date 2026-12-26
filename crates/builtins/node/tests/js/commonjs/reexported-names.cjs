const names = require("./conditional-names.cjs");
module.exports = { own: names.present };
if (globalThis.neverSet) module.exports = require("./conditional-names.cjs");
