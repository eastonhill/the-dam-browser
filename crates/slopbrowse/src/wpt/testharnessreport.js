// SlopBrowse's testharnessreport.js, served by `slopbrowse --wpt` in place
// of the checkout's. The runner enforces the timeout itself (and calls
// timeout() when it is up), and reads the results from window.__wptResult.
(function () {
    var TEST = ["PASS", "FAIL", "TIMEOUT", "NOTRUN", "PRECONDITION_FAILED"];
    var HARNESS = ["OK", "ERROR", "TIMEOUT", "PRECONDITION_FAILED"];
    setup({ output: false, explicit_timeout: true });
    add_completion_callback(function (tests, status) {
        var subtests = [];
        for (var i = 0; i < tests.length; i++) {
            var t = tests[i];
            subtests.push({
                name: String(t.name),
                status: TEST[t.status] || String(t.status),
                message: t.message == null ? null : String(t.message)
            });
        }
        window.__wptResult = JSON.stringify({
            status: HARNESS[status.status] || String(status.status),
            message: status.message == null ? null : String(status.message),
            subtests: subtests
        });
    });
})();
