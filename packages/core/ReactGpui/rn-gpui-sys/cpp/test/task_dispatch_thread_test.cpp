#include <react/threading/TaskDispatchThread.h>

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdio>
#include <mutex>
#include <string>
#include <type_traits>
#include <vector>

namespace {

int failures = 0;

void check(bool condition, const std::string& what) {
  if (!condition) {
    ++failures;
    std::fprintf(stderr, "FAIL: %s\n", what.c_str());
  }
}

void checkUsesSteadyClock() {
  constexpr bool isSteady = std::is_same_v<
      facebook::react::TaskDispatchThread::TimePoint::clock,
      std::chrono::steady_clock>;
  check(
      isSteady, "TaskDispatchThread::TimePoint uses std::chrono::steady_clock");
}

// Tasks queued with identical deadlines (and when an earlier task is queued
// while another is executing) must run in strict FIFO order without dropping
// or re-running tasks.
void checkFifoOrderingAndPreemptionSafety() {
  facebook::react::TaskDispatchThread dispatcher("TaskTest");
  std::mutex gateMutex;
  std::condition_variable gateCv;
  bool startedGate = false;
  bool releaseGate = false;

  std::vector<int> order;

  // Hold the worker busy while we enqueue a batch of equal-deadline tasks.
  dispatcher.runAsync([&] {
    {
      std::lock_guard<std::mutex> lock(gateMutex);
      startedGate = true;
    }
    gateCv.notify_all();
    std::unique_lock<std::mutex> lock(gateMutex);
    gateCv.wait(lock, [&] { return releaseGate; });
  });

  {
    std::unique_lock<std::mutex> lock(gateMutex);
    gateCv.wait_for(lock, std::chrono::seconds(5), [&] { return startedGate; });
  }

  constexpr int kCount = 64;
  for (int i = 0; i < kCount; ++i) {
    dispatcher.runAsync(
        [&, i] { order.push_back(i); }, std::chrono::milliseconds(20));
  }

  {
    std::lock_guard<std::mutex> lock(gateMutex);
    releaseGate = true;
  }
  gateCv.notify_all();

  // Wait until the delayed batch finishes by scheduling a barrier after them.
  std::mutex doneMutex;
  std::condition_variable doneCv;
  bool batchDone = false;
  dispatcher.runAsync(
      [&] {
        std::lock_guard<std::mutex> lock(doneMutex);
        batchDone = true;
        doneCv.notify_all();
      },
      std::chrono::milliseconds(40));

  {
    std::unique_lock<std::mutex> lock(doneMutex);
    const bool ok = doneCv.wait_for(
        lock, std::chrono::seconds(5), [&] { return batchDone; });
    check(ok, "fifo: delayed batch completed");
  }

  check(
      order.size() == kCount,
      "fifo: expected " + std::to_string(kCount) + " tasks, ran " +
          std::to_string(order.size()));
  bool strictlyOrdered = order.size() == kCount;
  for (int i = 0; strictlyOrdered && i < kCount; ++i) {
    if (order[i] != i) {
      strictlyOrdered = false;
    }
  }
  check(
      strictlyOrdered,
      "fifo: equal-deadline tasks executed in exact FIFO order");

  // Inserting an earlier-deadline task while a task runs must not drop the new
  // task or run the outer task twice. The negative delay forces inner onto
  // queue_.top() while outer is executing (inner.dispatchTime < outer's).
  std::atomic<int> outerRuns{0};
  std::atomic<int> innerRuns{0};
  dispatcher.runAsync([&] {
    if (outerRuns.fetch_add(1) == 0) {
      dispatcher.runAsync(
          [&] { innerRuns.fetch_add(1); }, std::chrono::milliseconds(-100));
    }
  });
  dispatcher.runSync([] {});
  dispatcher.runSync([] {});
  check(
      outerRuns.load() == 1 && innerRuns.load() == 1,
      "fifo: earlier-deadline task queued from running task executes once (outer=" +
          std::to_string(outerRuns.load()) +
          ", inner=" + std::to_string(innerRuns.load()) + ")");
}

} // namespace

int main() {
  checkUsesSteadyClock();
  checkFifoOrderingAndPreemptionSafety();

  if (failures != 0) {
    std::fprintf(
        stderr, "task_dispatch_thread_test: %d check(s) failed\n", failures);
    return 1;
  }
  std::printf("task_dispatch_thread_test: all checks passed\n");
  return 0;
}
