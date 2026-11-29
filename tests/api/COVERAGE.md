# Where the original Python tests went

The 39 tests in `tests/test_{accounts,lookup,server}.py` use `server.py` directly. The shared tests in this folder
cover the same behavior through HTTP, commands and data files, on either server. The shared tests
also cover more than the originals did. "Rust" marks a Rust unit
test for details that the shared tests can't check as closely.

| Original test | Now covered by |
|---|---|
| **test_accounts.py** | |
| test_closed_signups | test_accounts: test_closed_signups |
| test_failed_sign_ins_are_throttled_per_ip | test_accounts: test_failed_sign_ins_are_throttled_per_ip; Rust: throttle_window_expires |
| test_add_user_command | test_cli: test_add_user |
| test_passkey_sign_in | test_passkeys: test_passkey_sign_in, test_options |
| test_passkey_response_cannot_be_replayed | test_passkeys: same name; Rust: challenge_is_single_use_and_expires |
| test_passkey_from_another_site_is_refused | test_passkeys: same name; Rust: rejects_changed_login |
| test_unknown_or_removed_passkey_is_refused | test_passkeys: same name |
| test_challenges_are_bound_to_their_purpose_and_account | test_passkeys: same name |
| test_tampered_signature_is_refused | test_passkeys: same name; Rust: rejects_changed_login |
| **test_lookup.py** | |
| test_book_text_cannot_break_out_of_the_prompt | test_lookup: same name |
| test_streams_partial_json_and_returns_the_answer | test_lookup: test_streams_partial_answers, test_claude_request; Rust: partial_strings_match_jiter |
| test_without_callback_still_streams | test_lookup: test_claude_request (a non-streaming lookup sends `stream: true` to Claude) |
| test_fallback_discards_the_declined_models_text | test_lookup: same name; Rust: fallback_clears_text |
| test_stop_reasons | test_lookup: same name |
| test_api_errors_become_reader_messages | test_lookup: test_api_errors_and_retries, test_unreachable |
| test_shape_partial_and_final | test_lookup: test_partial_lines_stay_aligned, test_lines_are_kept, test_dictionary; Rust: shape_matches_python |
| test_is_short | test_lookup: test_short_selections_go_to_google |
| test_google_translate_parses_both_answer_shapes | test_lookup: test_google_answer_shapes, test_bad_google_answers_go_to_claude, test_short_selections_go_to_google |
| test_google_lookup | test_lookup: test_google_answer_shapes, test_short_selections_go_to_google, test_bad_google_answers_go_to_claude |
| test_error_line_and_cache_hit | test_lookup: test_cache |
| test_short_selection_goes_to_google_even_without_a_key | test_lookup: test_without_a_key |
| test_closing_the_popup_stops_claude | test_lookup: same name |
| **test_server.py** | |
| test_book_lifecycle | test_library: same name |
| test_accounts | test_accounts: test_accounts, test_only_hashes_are_stored |
| test_libraries_are_private | test_accounts: same name |
| test_rejects_bad_uploads | test_library: test_upload_names, test_upload_sizes |
| test_ids_and_paths_are_validated | test_library: test_ids_and_methods_are_validated; test_static: test_files_outside_public_stay_private, test_pages_and_headers |
| test_lookup_keeps_lines_and_limits_targets | test_lookup: test_input_is_checked, test_lines_are_kept, test_dictionary |
| test_short_lookup_uses_google_and_stream | test_lookup: test_short_selections_go_to_google, test_streams_partial_answers |
| test_lookup_without_key | test_lookup: test_without_a_key |
| test_response_json_skips_declined_text | test_lookup: test_fallback_discards_the_declined_models_text, test_answer_can_span_text_blocks; Rust: fallback_clears_text |
| test_parse_opds | test_store: test_gutenberg_search |
| test_wikisource_search_keeps_whole_works | test_store: test_wikisource_search |
| test_gutenberg_down_falls_back_to_the_mirror | test_store: same name |
| test_store_add_and_search | test_store: test_add_a_gutenberg_book, test_invalid_requests |
| test_wikisource_books_in_store | test_store: test_add_a_wikisource_book, test_wikisource_search |
| test_audio_search_and_tracks_parse_the_archive | test_store: test_audio_search, test_audio_tracks |
| test_audiobooks_in_library | test_store: same name, test_audio_search, test_invalid_requests |
| test_clean_patch_types | test_library: test_patch_types; Rust: patch_types_match_python |
