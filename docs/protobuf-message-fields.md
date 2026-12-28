# Douyin IM Protobuf field map

Evidence sources:

- Loaded web bundle `93791.36fe9dc9.js`, generated `im_proto` encode/decode methods.
- Loaded IM runtime bundle `80030.fbe4ae35.js`, `Message.fromServerMessage` and reference construction.
- Captured successful `SEND_MESSAGE` request/response and subsequent server message readback.

## Server MessageBody

| Field | Wire | SDK name | Parsed output |
| --- | --- | --- | --- |
| 1 | 2 | `conversation_id` | string |
| 2 | 0 | `conversation_type` | int32 |
| 3 | 0 | `server_message_id` | decimal string when unsafe as JS number |
| 4 | 0 | `index_in_conversation` | int64 |
| 5 | 0 | `conversation_short_id` | int64 |
| 6 | 0 | `message_type` | int32 |
| 7 | 0 | `sender` | int64 |
| 8 | 2 | `content` | JSON when valid, otherwise string |
| 9 | 2 | `ext` | `map<string,string>` |
| 10 | 0 | `create_time` | Unix milliseconds |
| 11 | 0 | `version` | int64 |
| 12 | 0 | `status` | int32 |
| 13 | 0 | `order_in_conversation` | int64 |
| 14 | 2 | `sec_sender` | string |
| 15 | 2 | `property_list` | `map<string,PropertyItemList>` |
| 16 | - | not defined | retained in `unknown_fields` if observed |
| 17 | 0 | `index_in_conversation_v2` | int64 |
| 18 | 2 | `reference_info` | `ReferenceInfo` |

Fields outside this table remain in `protocol.unknown_fields`. Field 21 has only
been observed as a monotonic varint on `message_type=50001` command messages.
The loaded SDK has no field 21 descriptor, so no semantic name is assigned.

## PropertyItemList

Field 15 is a map entry: field 1 is the property key and field 2 is a
`PropertyItemList`. Each list item is field 1 with this shape:

| Field | Name | Type |
| --- | --- | --- |
| 1 | `uid` | int64 |
| 2 | `sec_uid` | string |
| 3 | `create_time` | int64 |
| 4 | `idempotent_id` | string |
| 5 | `value` | string |

## Server ReferenceInfo

| Field | SDK name | Type |
| --- | --- | --- |
| 1 | `referenced_message_id` | int64 |
| 2 | `hint` | string, usually JSON |
| 3 | `ref_message_type` | int64 |
| 4 | `referenced_message_status` | int32 |
| 5 | `root_message_id` | int64 |
| 6 | `root_message_conv_index` | int64 |
| 7 | `ext` | `map<string,string>` |

The server currently also emits fields 8 and 9 for replies. Their values match
the referenced message's conversation index and v2 index in captured samples,
but the loaded SDK does not name them. They remain in
`reference_info.unknown_fields`.

## SendMessageRequestBody

| Field | SDK name | Type |
| --- | --- | --- |
| 1 | `conversation_id` | string |
| 2 | `conversation_type` | int32 |
| 3 | `conversation_short_id` | int64 |
| 4 | `content` | string |
| 5 | `ext` | `map<string,string>` |
| 6 | `message_type` | int32 |
| 7 | `ticket` | string |
| 8 | `client_message_id` | string |
| 9 | `mentioned_users` | repeated int64 |
| 10 | `ignore_badge_count` | bool |
| 11 | `ref_msg_info` | `ReferencedMessageInfo` |

`ReferencedMessageInfo` fields are: 1 `referenced_message_id`, 2 `hint`,
3 `root_message_id`, 4 `root_message_conv_index`, and 5 `ext`.

## SendMessageResponseBody

| Field | SDK name | Type |
| --- | --- | --- |
| 1 | `server_message_id` | int64 |
| 2 | `extra_info` | string |
| 3 | `status` | int32 (`SendMessageStatus`: `0=SEND_SUCCEED`, `1=USER_NOT_IN_CONVERSATION`, `2=CHECK_CONV_NOT_PASS`, `3=CHECK_MSG_NOT_PASS`, `4=CHECK_MSG_NOT_PASS_BUT_SELF_VISIBLE`) |
| 4 | `client_message_id` | string |
| 5 | `check_code` | int64 |
| 6 | `check_message` | string (may contain JSON with `decision_conf`) |

## ConversationInfoV2 & ConversationSettingInfo

Verified against Douyin Web IM proto descriptor (`77356.d01af2f5.js` `im_proto` + `79984.50b64ca7.js` `Conversation.unreadCount`):

| `ConversationInfoV2` Field | Wire | SDK name | Notes |
| --- | --- | --- | --- |
| 1 | 2 | `conversation_id` | string |
| 2 | 0 | `conversation_short_id` | int64 |
| 3 | 0 | `conversation_type` | int32 (`1=direct`, `2=group`) |
| 4 | 2 | `ticket` | string (transient; never stored in index/plans) |
| 6 | 2 | `first_page_participants` | `ParticipantsPage` |
| 7 | 0 | `participants_count` | int32 |
| 8 | 0 | `is_participant` | bool |
| 9 | 0 | `inbox_type` | int32 |
| 10 | 0 | `badge_count` | int32 (unread counter numerator) |
| 50 | 2 | `conversation_core_info` | `ConversationCoreInfo` |
| 51 | 2 | `conversation_setting_info` | `ConversationSettingInfo` |

| `ConversationSettingInfo` Field | Wire | SDK name | Notes |
| --- | --- | --- | --- |
| 1 | 2 | `conversation_id` | string |
| 2 | 0 | `conversation_short_id` | int64 |
| 3 | 0 | `conversation_type` | int32 |
| 4 | 0 | `min_index` | int64 |
| 5 | 0 | `read_index` | int64 |
| 6 | 0 | `mute` | int32 |
| 7 | 0 | `stick_on_top` | int32 |
| 8 | 0 | `inbox_type` | int32 |
| 9 | 2 | `ext` | `map<string,string>` |
| 10 | 0 | `setting_version` | int64 |
| 11 | 0 | `favorite` | int32 |
| 12 | 0 | `set_top_time` | int64 |
| 13 | 0 | `set_favorite_time` | int64 |
| 14 | 0 | `read_index_v2` | int64 |
| 15 | 0 | `min_index_v2` | int64 |
| 16 | 0 | `read_badge_count` | int32 (`unread_count = max(badge_count - read_badge_count, 0)` when `> 0`) |
| 30 | 0 | `push_status` | int32 |

## Init Responses (`2043` & `203`)

- **`2043 GET_MESSAGE_BY_INIT`** (`/v1/message/get_message_by_init`, `MessageByInitRequestBody`: `1=version`, `2=page`, `3=conv_limit`, `4=msg_limit`; `MessageByInitResponseBody` at `ResponseBody.f2043`: `1=repeated ConversationMessage { 1: ConversationInfoV2 conversations, 2: repeated MessageBody messages }`, `2=has_more`, `3=next_init_version`, `4=version`, `5=user_cursor`, `6=cmd_index`, `7=readconv_version`).
- **`203 GET_MESSAGES_BY_USER_INIT_V2`** (`/v2/message/get_by_user_init`, `MessagesPerUserInitV2ResponseBody` at `ResponseBody.f203`: `1=repeated MessageBody messages`, `2=repeated ConversationInfoV2 conversations`, `3=per_user_cursor`, `4=next_cursor`, `5=has_more`).

## Special `MessageType` Values

| `message_type` | SDK constant | Event classification |
| --- | --- | --- |
| 50001 | `MESSAGE_TYPE_COMMAND` | `event = "command"`, subtyped via `content.command_type` / `content.type` / `ext["s:command_type"]` (`1=mark_conversation_read`, `2=delete_message`, `3=delete_conversation`, `4=setting_info_update`, `6=core_info_update`, `7=participant_update`, `8=first_message`, `14=new_mark_conversation_read`; verified from `73512.b54fad4e.js`) |
| 50002 | `MESSAGE_TYPE_UPDATE_MESSAGE_EXT` | `message_ext_updated` (or `message_recalled` if `s:is_recalled == "true"`) |
| 50003 | `MESSAGE_TYPE_UPDATE_MIN_INDEX` | `min_index_updated` |
| 50004 | `MESSAGE_TYPE_USER_ACTION` | `user_action` |
| 50005 | `MESSAGE_TYPE_CONVERSATION_DESTROY` | `conversation_destroyed` |
| 50010 | `MESSAGE_TYPE_MODE_CHANGE` | `stranger_upgraded` |
| 50011 | `MESSAGE_TYPE_BLOCK_COMMAND` | `block_updated` |
| 50012 | `MESSAGE_TYPE_MARK_COMMAND` | `message_marked` |
| 50013 | `MESSAGE_TYPE_READ_COMMAND` | `read_receipt` |
| 50016 | `MESSAGE_TYPE_BATCH_UNMARK_COMMAND` | `message_unmarked` |
| 70001 / 70002 | `MESSAGE_TYPE_UPDATE_MESSAGE_PROPERTY` | `message_property_updated` |
