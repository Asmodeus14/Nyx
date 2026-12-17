/*
 * lbbrowse — start the Ladybird browser front-end on Nyx (stage 1 of the front-end plan).
 *
 * Like lbweb: Nyx's `exec` passes no arguments, so this sets Ladybird's environment and execve()s
 * /mnt/nvme/ladybird/bin/Ladybird with the URL read from /mnt/nvme/ladybird/url (one line), or
 * about:blank. Lives next to the bundle; not part of the boot image.
 *
 * Built a second time as `lbhttps` with -DNYX_URL=... (ports/ladybird/stage-bundle.sh): a one-step
 * HTTPS check on hardware, where the Terminal cannot edit the url file.
 */
#include <stdio.h>
#include <string.h>
#include <unistd.h>

#define ROOT "/mnt/nvme/ladybird"

int main(void)
{
    char url[1024] = "about:blank";
#ifdef NYX_URL
    snprintf(url, sizeof url, "%s", NYX_URL);
#else
    FILE *f = fopen(ROOT "/url", "r");
    if (f) {
        if (fgets(url, sizeof url, f)) url[strcspn(url, "\r\n")] = 0;
        fclose(f);
    }
#endif
    if (chdir(ROOT) != 0) { perror("lbbrowse: chdir"); return 1; }
    printf("lbbrowse: opening %s\n", url);
    fflush(stdout);
    // The SQL database (cookies, history, sessions) is ON. It used to need --disable-sql-database:
    // fcntl record locks were EINVAL, which SQLite reports as "disk I/O error". XDG_DATA_HOME puts
    // it on the ext4 disk, so history survives a reboot (HOME is tmpfs).
    // --certificate: RequestServer hands it to curl as CURLOPT_CAINFO. Without it curl falls back to
    // the CA path compiled into the vcpkg build, which does not exist on Nyx, and every https://
    // page fails verification. The bundle is the build host's ca-certificates (stage-bundle.sh).
    char *argv[] = { ROOT "/bin/Ladybird", "--force-cpu-painting", "--disable-sandbox",
                     "--certificate=" ROOT "/etc/cacert.pem", url, NULL };
    char *envp[] = {
        "HOME=/tmp", "TMPDIR=/tmp", "XDG_RUNTIME_DIR=/tmp",
        "XDG_DATA_HOME=" ROOT "/data",
        "ICU_DATA=/mnt/nvme/share/icu",
        "FONTCONFIG_FILE=" ROOT "/etc/fonts/fonts.conf",
        "PATH=" ROOT "/bin:" ROOT "/libexec",
        NULL,
    };
    execve(argv[0], argv, envp);
    perror("lbbrowse: execve");
    return 1;
}
