const fs = require('node:fs');
const path = require('node:path');

const PACKAGE_ROOT = path.resolve(__dirname, '..');

module.exports = (platform, arch) => {
  const libraries = {
    'darwin-arm64': 'libv8.dylib',
    'linux-x64': 'libv8.so',
  };
  const target = `${platform}-${arch}`;
  if (!Object.hasOwn(libraries, target)) return [];
  const library = path.join(PACKAGE_ROOT, 'lib', target, libraries[target]);
  return fs.existsSync(library) ? [library] : [];
};
