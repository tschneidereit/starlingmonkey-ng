exports.early = 1;
exports.result = require("./attempt.cjs")(require, "./imports-running.mjs");
exports.late = 1;
