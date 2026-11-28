/**
 * InteractionManager for desktop.
 *
 * React Native 0.87, which this runtime builds on, removed InteractionManager
 * from core. Apps and libraries written for 0.86 and earlier still import it
 * (react-native-draggable-flatlist, Expo Router's stack card). This restores
 * React Native 0.86's implementation: a deprecated stub that runs each task in
 * a `setImmediate` batch and tracks no interactions.
 *
 * @format
 */

const invariant = require('invariant');

// The 0.86 stub never rejects the returned promise; it rethrows on a later
// turn instead.
function reject(error) {
  setTimeout(() => {
    throw error;
  }, 0);
}

function toError(value) {
  return value instanceof Error ? value : new Error(String(value));
}

function runTask(task, resolve) {
  if (typeof task === 'object' && task !== null) {
    if (typeof task.gen === 'function') {
      task.gen().then(resolve, reject);
    } else if (typeof task.run === 'function') {
      try {
        task.run();
        resolve();
      } catch (error) {
        reject(toError(error));
      }
    } else {
      reject(new TypeError(`Task "${task.name}" missing gen or run.`));
    }
  } else if (typeof task === 'function') {
    try {
      task();
      resolve();
    } catch (error) {
      reject(toError(error));
    }
  } else {
    reject(new TypeError('Invalid task of type: ' + typeof task));
  }
}

const InteractionManager = {
  Events: {
    interactionStart: 'interactionStart',
    interactionComplete: 'interactionComplete',
  },

  runAfterInteractions(task) {
    let immediateID;
    const promise = new Promise(resolve => {
      immediateID = setImmediate(() => runTask(task, resolve));
    });
    return {
      then: promise.then.bind(promise),
      cancel() {
        clearImmediate(immediateID);
      },
    };
  },

  createInteractionHandle() {
    return -1;
  },

  clearInteractionHandle(handle) {
    invariant(!!handle, 'InteractionManager: Must provide a handle to clear.');
  },

  addListener() {
    return { remove() {} };
  },

  setDeadline() {},
};

export default InteractionManager;
