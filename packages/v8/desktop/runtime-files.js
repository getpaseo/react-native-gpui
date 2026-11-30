const fs = require('node:fs');
const path = require('node:path');

const PACKAGE_ROOT = path.resolve(__dirname, '..');

module.exports = (platform, arch) => {
  if (platform !== 'linux' || arch !== 'x64') return [];
  const library = path.join(PACKAGE_ROOT, 'lib', 'linux-x64', 'libv8.so');
  return fs.existsSync(library) ? [library] : [];
};
