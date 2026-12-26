const attempt = require("./attempt.cjs");
module.exports = ["./importer.mjs", "./importer-dep.mjs"].map((specifier) => attempt(require, specifier));
