/*
 * lbweb — run Ladybird's own LibWeb tests (test-web) on Nyx.
 *
 * Nyx's `exec` and `probes` start a program with no arguments, and test-web needs a dozen. This
 * launcher is the bridge: it sets the environment Ladybird expects, chdirs into the installed tree,
 * and execve()s test-web with its arguments. stdout/stderr are inherited, so under `probes` the whole
 * run lands on screen and in /mnt/nvme/probes.log.
 *
 * Layout (put on the NVMe by the QEMU harness, later by the installer):
 *   /mnt/nvme/ladybird/bin/test-web
 *   /mnt/nvme/ladybird/libexec/{WebContent,RequestServer,ImageDecoder,Compositor,WebWorker}
 *   /mnt/nvme/ladybird/share/Lagom/...        resources (fonts, icons, themes)
 *   /mnt/nvme/ladybird/tests/LibWeb/...       a subset of Tests/LibWeb
 *   /mnt/nvme/ladybird/filter                 optional: the --filter glob (one line)
 */
#include <stdio.h>
#include <string.h>
#include <unistd.h>

#define ROOT "/mnt/nvme/ladybird"

int main(void)
{
    char filter[256] = "*";
    FILE *f = fopen(ROOT "/filter", "r");
    if (f) {
        if (fgets(filter, sizeof filter, f)) filter[strcspn(filter, "\r\n")] = 0;
        fclose(f);
    }
    if (access(ROOT "/bin/test-web", X_OK) != 0) {
        printf("lbweb: %s/bin/test-web not installed\n", ROOT);
        printf("lbweb: FAILED (not installed)\n");
        return 1;
    }
    if (chdir(ROOT) != 0) { perror("lbweb: chdir"); return 1; }
    printf("lbweb: running Ladybird test-web, filter '%s'\n", filter);
    fflush(stdout);

    char *argv[] = {
        ROOT "/bin/test-web",
        "--test-path", ROOT "/tests/LibWeb",
        "--results-dir", "/tmp/lb-results",
        "--filter", filter,
        "--test-concurrency", "1",
        "--per-test-timeout", "120",
        "--force-cpu-painting",
        "--disable-sandbox",
        NULL,
    };
    char *envp[] = {
        "HOME=/tmp",
        "TMPDIR=/tmp",
        "XDG_RUNTIME_DIR=/tmp",
        "ICU_DATA=/mnt/nvme/share/icu",
        "FONTCONFIG_FILE=" ROOT "/etc/fonts/fonts.conf",
        "PATH=" ROOT "/bin:" ROOT "/libexec",
        NULL,
    };
    execve(argv[0], argv, envp);
    perror("lbweb: execve test-web");
    printf("lbweb: FAILED (execve)\n");
    return 1;
}
