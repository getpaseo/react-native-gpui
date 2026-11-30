module.exports = {
  dependency: {
    platforms: {
      desktop: {
        cmake: 'desktop',
        jsEngine: {
          name: 'v8',
          register: 'rn_gpui_register_js_engine_v8',
          bundle: './desktop/bundle.js',
          runtimeFiles: './desktop/runtime-files.js',
        },
      },
    },
  },
};
