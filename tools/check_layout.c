/* Prints the sizes of the libfpv structs the mod's Rust bindings mirror
 * (src/fpv.rs, EXPECTED_SIZES). Build and run with tools/check_layout.ps1,
 * after any libfpv update, and update EXPECTED_SIZES and the bindings if a
 * number changes. */
#define LIBFPV_STATIC
#include <stdio.h>
#include <stddef.h>
#include "libfpv.h" /* bin/libfpv-<LIBFPV_VERSION>, tools/fetch_libfpv.ps1 (check_layout.ps1 passes /I) */

#define P(T) printf("(\"%s\", %zu),\n", #T, sizeof(T))

int main(void) {
    P(fpv_global_config);
    P(fpv_drone_desc);
    P(fpv_camera);
    P(fpv_motor_state);
    P(fpv_impact);
    P(fpv_video_feed);
    P(fpv_ghost);
    P(fpv_frame);
    P(fpv_draw_cmd);
    P(fpv_draw_list);
    P(fpv_control_desc);
    P(fpv_input_status);
    P(fpv_raycast_hit_ex);
    P(fpv_mesh);
    P(fpv_transform);
    P(fpv_replay_state);
    printf("offsetof(fpv_frame, video_feed) = %zu\n", offsetof(fpv_frame, video_feed));
    printf("offsetof(fpv_frame, ghost) = %zu\n", offsetof(fpv_frame, ghost));
    printf("offsetof(fpv_frame, camera) = %zu\n", offsetof(fpv_frame, camera));
    printf("offsetof(fpv_frame, osd) = %zu\n", offsetof(fpv_frame, osd));
    return 0;
}
