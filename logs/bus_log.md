[2026-06-06 12:47:11.217] web_interface -> ollama_server: {"correlation_id":1780764431217,"prompt":"hi","type":"chat_request"}
[2026-06-06 12:47:38.664] ollama_lan -> cpu: {"correlation_id":1780764431217,"msg":"Hello! 👋 How can I assist you today?","type":"llm_response"}
[2026-06-06 12:47:38.666] ollama_lan -> web_interface: {"correlation_id":1780764431217,"msg":"Hello! 👋 How can I assist you today?","type":"llm_output"}
[2026-06-06 12:47:38.668] ollama_server -> web_interface: {"llm":"server","msg":"Hello! 👋 How can I assist you today?","reply_to":"web_interface","type":"ollama_response"}
[2026-06-08 00:27:45.124] test -> ollama: hello[2026-06-08 00:27:45.124] ollama -> web_interface: {"msg":"test error — should not panic","type":"error"}

[2026-06-08 00:27:45.124] gemini -> web_interface: {"msg":"GEMINI_API_KEY environment variable is not set or empty","type":"error"}
[2026-06-11 00:31:26.316] test_harness -> nonexistent: {"type":"ping"}
[2026-06-11 00:31:26.316] harness -> test_harness: {"type":"error","msg":"test failure"}[2026-06-11 00:31:26.316] harness -> ollama_local: {"type":"chat_request","prompt":"hello"}[2026-06-11 00:31:26.316] harness -> test_harness: not valid json {[2026-06-11 00:31:26.316] harness -> test_topic: {"seq":0}



[2026-06-11 00:31:26.321] harness -> test_topic: {"seq":1}
[2026-06-11 00:31:26.321] harness -> test_topic: {"seq":2}
[2026-06-11 00:31:26.322] harness -> test_topic: {"seq":3}
[2026-06-11 00:31:26.322] harness -> test_topic: {"seq":4}
[2026-06-11 00:35:39.343] harness -> test_harness: {"type":"error","msg":"test failure"}
[2026-06-11 00:41:55.568] harness -> ollama_local: {"type":"chat_request","prompt":"hello"}[2026-06-11 00:41:55.568] harness -> test_topic: {"seq":0}
[2026-06-11 00:41:55.568] test_harness -> nonexistent: {"type":"ping"}
[2026-06-11 00:41:55.568] harness -> test_harness: not valid json {[2026-06-11 00:41:55.568] harness -> test_harness: {"type":"error","msg":"test failure"}


[2026-06-11 00:41:55.572] harness -> test_topic: {"seq":1}
[2026-06-11 00:41:55.573] harness -> test_topic: {"seq":2}
[2026-06-11 00:41:55.575] harness -> test_topic: {"seq":3}
[2026-06-11 00:41:55.575] harness -> test_topic: {"seq":4}
[2026-06-11 00:51:44.418] harness -> test_topic: {"seq":0}[2026-06-11 00:51:44.418] harness -> test_harness: {"type":"error","msg":"test failure"}
[2026-06-11 00:51:44.418] harness -> ollama_local: {"type":"chat_request","prompt":"hello"}[2026-06-11 00:51:44.419] harness -> test_harness: not valid json {[2026-06-11 00:51:44.419] test_harness -> nonexistent: {"type":"ping"}



[2026-06-11 00:51:44.427] harness -> test_topic: {"seq":1}
[2026-06-11 00:51:44.428] harness -> test_topic: {"seq":2}
[2026-06-11 00:51:44.429] harness -> test_topic: {"seq":3}
[2026-06-11 00:51:44.429] harness -> test_topic: {"seq":4}
[2026-06-11 01:08:10.868] harness -> test_topic: {"seq":0}[2026-06-11 01:08:10.868] harness -> test_harness: not valid json {[2026-06-11 01:08:10.868] harness -> test_harness: {"type":"error","msg":"test failure"}[2026-06-11 01:08:10.868] test_harness -> nonexistent: {"type":"ping"}[2026-06-11 01:08:10.868] harness -> ollama_local: {"type":"chat_request","prompt":"hello"}




[2026-06-11 01:08:10.871] harness -> test_topic: {"seq":1}
[2026-06-11 01:08:10.872] harness -> test_topic: {"seq":2}
[2026-06-11 01:08:10.873] harness -> test_topic: {"seq":3}
[2026-06-11 01:08:10.873] harness -> test_topic: {"seq":4}
[2026-07-19 00:27:17.228] test -> ollama: hello
[2026-07-19 00:27:17.229] ollama -> web_interface: {"msg":"test error — should not panic","type":"error"}[2026-07-19 00:27:17.229] gemini -> web_interface: {"msg":"GEMINI_API_KEY environment variable is not set or empty","type":"error"}

[2026-11-28 20:24:55.892] test -> web_interface (5 chars)
[2026-11-28 20:24:55.892] test -> web_interface (3 chars)
[2026-11-28 20:24:57.800] cpu -> web_interface (85 chars)
[2026-11-28 20:24:57.919] test -> ollama (5 chars)
[2026-11-28 20:24:57.924] tool_executor -> web_interface (235 chars)
[2026-11-28 20:24:57.935] tool_executor -> web_interface (235 chars)
[2026-11-28 20:25:00.368] gemini -> web_interface (80 chars)
[2026-11-28 20:25:00.372] ollama -> web_interface (56 chars)
[2026-11-28 20:25:00.838] config -> web_interface (118 chars)
[2026-11-28 20:25:00.839] manifest -> web_interface (120 chars)
[2026-11-28 20:25:00.839] system -> web_interface (118 chars)
[2026-11-28 20:25:00.848] system -> web_interface (447 chars)
[2026-11-29 23:45:05.337] test -> web_interface (5 chars)
[2026-11-29 23:45:05.338] test -> web_interface (3 chars)
[2026-11-29 23:45:07.272] cpu -> web_interface (85 chars)
[2026-11-29 23:45:07.459] test -> ollama (5 chars)
[2026-11-29 23:45:07.474] tool_executor -> web_interface (235 chars)
[2026-11-29 23:45:07.485] tool_executor -> web_interface (235 chars)
[2026-11-29 23:45:09.638] gemini -> web_interface (80 chars)
[2026-11-29 23:45:09.642] ollama -> web_interface (56 chars)
[2026-11-29 23:45:10.122] config -> web_interface (118 chars)
[2026-11-29 23:45:10.122] manifest -> web_interface (120 chars)
[2026-11-29 23:45:10.123] system -> web_interface (118 chars)
[2026-11-29 23:45:10.133] system -> web_interface (447 chars)
[2026-12-12 03:19:13.607] test -> web_interface (5 chars)
[2026-12-12 03:19:13.615] test -> web_interface (3 chars)
[2026-12-12 03:19:16.147] cpu -> ollama_local (250 chars)
[2026-12-12 03:19:18.645] cpu -> web_interface (85 chars)
[2026-12-12 03:19:19.980] tool_executor -> web_interface (235 chars)
[2026-12-12 03:19:22.191] test -> ollama (5 chars)
[2026-12-12 03:19:22.235] tool_executor -> web_interface (235 chars)
[2026-12-12 03:19:22.241] gemini -> web_interface (80 chars)
[2026-12-12 03:19:23.086] ollama -> web_interface (56 chars)
[2026-12-12 03:19:24.986] config -> web_interface (118 chars)
[2026-12-12 03:19:24.986] manifest -> web_interface (120 chars)
[2026-12-12 03:19:24.987] system -> web_interface (118 chars)
[2026-12-12 03:19:25.031] system -> web_interface (447 chars)
[2026-12-12 03:19:36.342] subagent_registry -> web_interface (257 chars)
[2026-12-12 03:19:36.343] subagent_registry -> web_interface (264 chars)
[2026-12-12 03:19:40.375] test -> web_interface (5 chars)
[2026-12-12 03:19:40.376] test -> web_interface (3 chars)
[2026-12-12 03:19:41.764] cpu -> ollama_local (250 chars)
[2026-12-12 03:19:42.994] cpu -> web_interface (86 chars)
[2026-12-12 03:19:44.503] tool_executor -> web_interface (235 chars)
[2026-12-12 03:19:44.546] tool_executor -> web_interface (235 chars)
[2026-12-12 03:19:46.452] test -> ollama (5 chars)
[2026-12-12 03:19:46.806] gemini -> web_interface (80 chars)
[2026-12-12 03:19:47.269] ollama -> web_interface (56 chars)
[2026-12-12 03:19:49.386] config -> web_interface (118 chars)
[2026-12-12 03:19:49.387] manifest -> web_interface (120 chars)
[2026-12-12 03:19:49.387] system -> web_interface (118 chars)
[2026-12-12 03:19:49.430] system -> web_interface (447 chars)
[2026-12-12 03:20:00.855] subagent_registry -> web_interface (257 chars)
[2026-12-12 03:20:00.856] subagent_registry -> web_interface (264 chars)
[2026-12-12 03:20:05.928] harness -> test_topic (9 chars)
[2026-12-12 03:20:05.926] harness -> test_harness (37 chars)
[2026-12-12 03:20:05.934] harness -> test_topic (9 chars)
[2026-12-12 03:20:05.926] test_harness -> test_harness (16 chars)
[2026-12-12 03:20:05.934] harness -> test_topic (9 chars)
[2026-12-12 03:20:05.930] test_harness -> ollama_local (40 chars)
[2026-12-12 03:20:05.934] harness -> test_topic (9 chars)
[2026-12-12 03:20:05.934] harness -> test_topic (9 chars)
[2026-12-12 03:20:05.942] test_harness -> nonexistent (15 chars)
[2026-12-12 03:20:05.999] test_harness -> test_harness (15 chars)
[2026-12-12 06:55:38.280] test -> web_interface (5 chars)
[2026-12-12 06:55:38.286] test -> web_interface (3 chars)
[2026-12-12 06:55:40.947] cpu -> ollama_local (250 chars)
[2026-12-12 06:55:43.121] cpu -> web_interface (86 chars)
[2026-12-12 06:55:44.588] test -> ollama (5 chars)
[2026-12-12 06:55:44.638] tool_executor -> web_interface (235 chars)
[2026-12-12 06:55:46.779] tool_executor -> web_interface (235 chars)
[2026-12-12 06:55:46.785] gemini -> web_interface (80 chars)
[2026-12-12 06:55:47.415] ollama -> web_interface (56 chars)
[2026-12-12 06:55:49.472] config -> web_interface (118 chars)
[2026-12-12 06:55:49.473] manifest -> web_interface (120 chars)
[2026-12-12 06:55:49.473] system -> web_interface (118 chars)
[2026-12-12 06:55:49.517] system -> web_interface (447 chars)
[2026-12-12 06:56:00.769] subagent_registry -> web_interface (257 chars)
[2026-12-12 06:56:00.770] subagent_registry -> web_interface (264 chars)
[2026-12-12 06:56:04.906] test -> web_interface (5 chars)
[2026-12-12 06:56:04.907] test -> web_interface (3 chars)
[2026-12-12 06:56:06.299] cpu -> ollama_local (250 chars)
[2026-12-12 06:56:07.584] cpu -> web_interface (86 chars)
[2026-12-12 06:56:09.060] tool_executor -> web_interface (235 chars)
[2026-12-12 06:56:09.104] tool_executor -> web_interface (235 chars)
[2026-12-12 06:56:10.994] test -> ollama (5 chars)
[2026-12-12 06:56:11.478] gemini -> web_interface (80 chars)
[2026-12-12 06:56:11.941] ollama -> web_interface (56 chars)
[2026-12-12 06:56:14.082] config -> web_interface (118 chars)
[2026-12-12 06:56:14.082] manifest -> web_interface (120 chars)
[2026-12-12 06:56:14.083] system -> web_interface (118 chars)
[2026-12-12 06:56:14.129] system -> web_interface (447 chars)
[2026-12-12 06:56:25.559] subagent_registry -> web_interface (257 chars)
[2026-12-12 06:56:25.559] subagent_registry -> web_interface (264 chars)
[2026-12-12 06:56:30.513] harness -> test_harness (37 chars)
[2026-12-12 06:56:30.513] harness -> test_topic (9 chars)
[2026-12-12 06:56:30.516] harness -> test_topic (9 chars)
[2026-12-12 06:56:30.516] harness -> test_topic (9 chars)
[2026-12-12 06:56:30.516] harness -> test_topic (9 chars)
[2026-12-12 06:56:30.516] harness -> test_topic (9 chars)
[2026-12-12 06:56:30.513] test_harness -> test_harness (16 chars)
[2026-12-12 06:56:30.515] test_harness -> ollama_local (40 chars)
[2026-12-12 06:56:30.524] test_harness -> nonexistent (15 chars)
[2026-12-12 06:56:30.580] test_harness -> test_harness (15 chars)
