const attempt = require("./attempt.cjs");
module.exports = ["./ring-b.mjs", "./imports-ring.mjs"].map((specifier) => attempt(require, specifier));
