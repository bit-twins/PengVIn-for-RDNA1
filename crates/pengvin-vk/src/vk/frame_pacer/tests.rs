use super::*;

const MS: u64 = 1_000_000;

#[test]
fn translates_vk_submit_info_with_timeline_semaphore_to_submit2() {
    let wait_sems = [11u64];
    let wait_stages = [0x0000_0400u32]; // COLOR_ATTACHMENT_OUTPUT
    let cmds = [22usize, 33usize];
    let sig_sems = [44u64];
    let wait_vals = [7u64];
    let sig_vals = [8u64];
    let timeline = VkTimelineSemaphoreSubmitInfo {
        sType: VK_STRUCTURE_TYPE_TIMELINE_SEMAPHORE_SUBMIT_INFO,
        pNext: null(),
        waitSemaphoreValueCount: 1,
        pWaitSemaphoreValues: wait_vals.as_ptr(),
        signalSemaphoreValueCount: 1,
        pSignalSemaphoreValues: sig_vals.as_ptr(),
    };
    let submit = VkSubmitInfo {
        sType: VK_STRUCTURE_TYPE_SUBMIT_INFO,
        pNext: (&raw const timeline).cast(),
        waitSemaphoreCount: 1,
        pWaitSemaphores: wait_sems.as_ptr(),
        pWaitDstStageMask: wait_stages.as_ptr(),
        commandBufferCount: 2,
        pCommandBuffers: cmds.as_ptr(),
        signalSemaphoreCount: 1,
        pSignalSemaphores: sig_sems.as_ptr(),
    };

    let translated =
        unsafe { translate_submit_info(&[submit]) }.expect("should translate timeline submit");
    assert_eq!(translated.len(), 1);
    let s2 = translated[0].view().raw();
    assert_eq!(s2.sType, VK_STRUCTURE_TYPE_SUBMIT_INFO_2);
    assert_eq!(s2.waitSemaphoreInfoCount, 1);
    assert_eq!(s2.commandBufferInfoCount, 2);
    assert_eq!(s2.signalSemaphoreInfoCount, 1);
    unsafe {
        assert_eq!((*s2.pWaitSemaphoreInfos).semaphore, 11);
        assert_eq!((*s2.pWaitSemaphoreInfos).value, 7);
        assert_eq!((*s2.pWaitSemaphoreInfos).stageMask, 0x0000_0400);
        assert_eq!((*s2.pCommandBufferInfos).commandBuffer, 22);
        assert_eq!((*s2.pCommandBufferInfos.add(1)).commandBuffer, 33);
        assert_eq!((*s2.pSignalSemaphoreInfos).semaphore, 44);
        assert_eq!((*s2.pSignalSemaphoreInfos).value, 8);
    }

    // Unknown pNext safely returns None so caller falls back to raw vkQueueSubmit.
    let unknown = BaseInStructure {
        s_type: 999_999,
        p_next: null(),
    };
    let bad = VkSubmitInfo {
        pNext: (&raw const unknown).cast(),
        ..submit
    };
    assert!(unsafe { translate_submit_info(&[bad]) }.is_none());
}

#[test]
fn stall_sample_does_not_make_the_next_gpu_timed_interval_stall_again() {
    let mut c = Controller::default();
    for _ in 0..16 { c.on_frame(20 * MS, 0); }
    c.on_frame(100 * MS, 100 * MS);
    let next = c.wait_time(0);
    println!("one isolated stall next interval {} ns", next);
    assert!(next < 50 * MS);
    assert_eq!(c.wait_time(60 * MS), 60 * MS);
    for _ in 0..8 { c.on_frame(20 * MS, 0); }
    assert!(c.wait_time(0) < 22 * MS);
}
#[test]
fn genuine_sustained_slower_scene_still_raises_the_average() {
    let mut c = Controller::default();
    for _ in 0..16 { c.on_frame(20 * MS, 0); }
    for _ in 0..24 { c.on_frame(100 * MS, 0); }
    assert!(c.avg_frame_time >= 99 * MS);
    assert!(c.wait_time(0) >= 98 * MS);
    assert_eq!(c.wait_time(120 * MS), 120 * MS);
}
#[test]
fn warmup_counts_only_valid_samples_and_reset_restarts_warmup() {
    let mut c = Controller::default();
    for _ in 0..7 { c.on_frame(20 * MS, 0); }
    for _ in 0..40 { c.on_frame(0, 0); }
    c.on_frame(100 * MS, 100 * MS);
    assert!(c.wait_time(0) > 100 * MS, "invalid samples must not exhaust warmup");
    c.reset();
    assert_eq!(c.wait_time(0), 0);
    for _ in 0..8 { c.on_frame(20 * MS, 0); }
    c.on_frame(100 * MS, 100 * MS);
    assert!(c.wait_time(0) < 50 * MS, "the ninth valid sample is clipped");
    c.reset();
    c.on_frame(100 * MS, 100 * MS);
    assert!(c.wait_time(0) >= 95 * MS);
}
#[test]
fn exact_cap_and_span_deadline_behavior_remain_intact() {
    let mut c = Controller::default();
    c.on_frame(20 * MS, 0);
    assert_eq!(c.wait_time(33 * MS), 33 * MS);
    let (first, _) = c.next_deadline(0, 33 * MS);
    let (second, _) = c.next_deadline(first, 33 * MS);
    assert_eq!((first, second), (33 * MS, 66 * MS));
    c.on_span(20 * MS, 5 * MS, 0, false);
    assert_eq!(c.wait_time(33 * MS), 33 * MS);
    assert!(c.wait_time(0) > 0);
}
