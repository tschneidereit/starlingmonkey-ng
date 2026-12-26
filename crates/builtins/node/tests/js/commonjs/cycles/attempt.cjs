// The names of the exports of `require(specifier)`, or its error.
module.exports = (require, specifier) => {
  try {
    return Object.keys(require(specifier)).join();
  } catch (error) {
    return `${error.name} ${error.code} ${error.message}`;
  }
};
