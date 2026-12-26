// The CommonJS wrapper's parameters can't be redeclared, so this entry script is an ES module.
const module = 1;
if (typeof require !== "undefined" || module !== 1) throw new Error("ran as CommonJS");
