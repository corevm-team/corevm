#!/bin/bash
# Only --list may run outside tests/qemu/single.py.
set -euo pipefail
if [[ $# == 2 && $1 == --list ]]; then
    worker=$2
elif [[ $# == 0 ]]; then
    test -b /dev/vdb
    test "$(cat /sys/block/vdb/ro)" = 1
    test "$(ls /sys/class/net)" = lo
    test -d /proc/self/fd
    export TMPDIR="$PWD"
    worker=./vgpu-tests
    if [[ -x ./worker-verified ]]; then worker=./worker-verified; fi
else
    echo "Usage: guest-test.sh [--list TEST_BINARY]" >&2
    exit 2
fi
test -x "$worker"

# Reviewed CPU cases from af6b751. The CVB1 parent alone starts the ignored
# external_cpu_worker. Never select a new renderer test by default.
cases=(
    adapter::tests::missing_pci_extension_reaches_caller_even_after_a_match
    adapter::tests::pci_selection_survives_order_and_rejects_missing_or_ambiguous_identity
    tests::bounded_fixed_operation
    worker::release::stream_tests::eof_at_every_offset_leaves_only_the_missing_release_unresolved
    worker::release::stream_tests::length_limit_and_resynchronization_preserve_the_next_session
    worker::release::stream_tests::one_stream_preserves_sessions_across_fragment_boundaries
    worker::sessions::control::tests::booking_sequence_cannot_wrap_or_cross_process_boundaries
    worker::sessions::control::tests::booking_tracks_one_plan_across_updates_and_unused_slots
    worker::sessions::control::tests::cvb1_control_rejections_from_bad_magic_and_scheduler_guards
    worker::sessions::control::tests::lost_control_cannot_publish_unused_slot_after_hangup
    worker::sessions::control::tests::overlapping_start_generations_do_not_credit_the_successor_twice
    worker::sessions::control::tests::rejected_time_only_change_keeps_plan_for_next_vram_only_update
    worker::sessions::control::tests::typed_status_preserves_binding_and_checks_limits_independently
    worker::sessions::control::tests::vram_overbooking_keeps_published_booking_and_active_usage
    worker::sessions::tests::bounded_ingress_until_response
    worker::tests::aborted_capped_reply_cannot_bypass_cooldown
    worker::tests::booking::eof_is_distinct_from_finish_booking_and_explicit_release
    worker::tests::booking::incomplete_pipe_event_never_replaces_the_last_booking
    worker::tests::booking::invalid_last_sequence_or_truncated_release_preserves_history
    worker::tests::booking::only_one_exact_authorized_session_may_finish
    worker::tests::booking::oversized_pipe_line_cannot_inject_a_booking_suffix
    worker::tests::booking::shared_pipe_preserves_fragmented_records
    worker::tests::budgets::abi_rejects_whole_plan_without_partial_output
    worker::tests::budgets::concurrent_socket_load
    worker::tests::budgets::live_broker_updates_are_generation_bound
    worker::tests::budgets::live_change_is_atomic_and_preserves_service
    worker::tests::budgets::measured_service_shares_caps_and_idle_time
    worker::tests::budgets::server_plan_admission_edges
    worker::tests::budgets::two_broker_listeners_preserve_changed_ffi_budgets_and_generations
    worker::tests::budgets::vram_only_update_preserves_measured_time_and_pending_cap
    worker::tests::cvb1::cvb1_exact_bytes_one_pending_and_uncertain_responses
    worker::tests::cvb1::cvb1_unanswered_request_expires_without_retry
    worker::tests::cvb1::cvb1_unread_ack_stays_with_ended_session_after_reconnect
    worker::tests::cvb1::server_owned_socket_drives_cpu_child
    worker::tests::independent_host_budgets
    worker::tests::lifecycle::abandoned_broker_and_failed_reopen_return_every_descriptor
    worker::tests::lifecycle::backend_unwind_interrupts_prior_cooldown_without_reuse
    worker::tests::lifecycle::exhausted_output_credits_during_policy_update_and_close
    worker::tests::lifecycle::fatal_boundaries_close_idle_and_active_peers_and_retire_ledger
    worker::tests::lifecycle::full_listener_fails_promptly_and_drops_prior_connections
    worker::tests::lifecycle::lost_control_mid_record_closes_active_session
    worker::tests::lifecycle::weighted_eof_before_last_write_still_reports_lost_reply
    worker::tests::lost_measurement_stops_worker
    worker::tests::overloaded_nonreader_does_not_block_peer
    worker::tests::partial_abort_relogin_and_resource_return_while_peer_is_busy
    worker::tests::pipelined_isolation_and_pacing
    worker::tests::prestart::lost_control_before_rejected_reconnect_never_opens_unused_key
    worker::tests::prestart::never_opened_client_returns_policy_only_after_final_eof
    worker::tests::prestart::verified_then_abandoned_before_first_guest_frame
    worker::tests::rejected_policy_identifies_offender_before_render
    worker::tests::same_private_listener_three_generations_and_replacement_rejected
    worker::tests::settlement::bounded_wait_during_joins_idle_and_reentry
    worker::tests::settlement::delayed_release_cannot_retire_reused_vm_handle
    worker::tests::settlement::incomplete_or_inconsistent_release_is_not_a_completion
    worker::tests::settlement::reconnect_and_restart_do_not_reuse_a_completion
    worker::tests::single_defaults_and_host_overrides
    worker::tests::validate_before_connecting
    worker::transport_test::lost_worker_after_submit_reports_failure_and_releases_budget
    worker::transport_test::native_control_queue_to_worker_and_back
    worker::transport_test::weighted_partial_reply_signals_one_native_config_interrupt
)
# Execute directly. With an explicit ld-linux invocation current_exe() in
# server_owned_socket_drives_cpu_child would point at the loader.
listing=$("$worker" --list --exact "${cases[@]}")
if [[ $# == 2 ]]; then printf '%s\n' "$listing"; fi
if [[ ${listing##*$'\n'} != '60 tests, 0 benchmarks' ]]; then
    echo "Expected all 60 CPU tests from af6b751" >&2
    exit 1
fi
if [[ $# == 2 ]]; then exit 0; fi

"$worker" --exact "${cases[@]}" --test-threads=1 --color never | tee worker.log
grep -q '^test result: ok\. 60 passed; 0 failed; 0 ignored;' worker.log
