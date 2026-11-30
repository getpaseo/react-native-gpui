// V8 runs the Metro bundle as JavaScript source; there is no compile step.
// The transform profile matches Hermes so both engines run the same code.
module.exports = {
  metroConfig: () => ({
    transformer: { unstable_transformProfile: 'hermes-stable' },
  }),
};
